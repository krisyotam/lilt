//! The floating dictation bar, a copy of the original `bar.html`: same views,
//! window sizes, colours, icons, tooltips and timing. The window resizes for
//! each view and stays bottom-centred on the primary monitor, 8 px above its
//! bottom edge, so it never covers more of the screen than the view needs.
use gpui::{
    AnyElement, App, AssetSource, BoxShadow, Context, FontWeight, Hsla, Pixels,
    SharedString, Window, div, point, prelude::*, px, rgb, rgba, svg,
};
use lilt::runtime::{Action, Backend};
use serde_json::Value;
use std::{
    borrow::Cow,
    rc::Rc,
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection,
    protocol::{
        randr::ConnectionExt as _,
        xproto::{AtomEnum, ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt as _},
    },
    rust_connection::RustConnection,
};

/// Opens the hub: `None` for its current page, `Some(page)` for a page.
pub type Open = Rc<dyn Fn(Option<&'static str>, &mut App)>;

pub const TITLE: &str = "lilt bar";
const BARS: usize = 18;

// The icons from bar.html, drawn in the element's text colour.
const MIC: &str = r##"<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="2.2" stroke-linecap="round"><rect x="9" y="2.5" width="6" height="12" rx="3" fill="#000" stroke="none"/><path d="M5 11a7 7 0 0 0 14 0M12 18v3.5"/></svg>"##;
const REC: &str = r##"<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="2.4"><circle cx="12" cy="12" r="8.5"/><circle cx="12" cy="12" r="4.2" fill="#000" stroke="none"/></svg>"##;
const CHEV: &str = r##"<svg width="9" height="9" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="3" stroke-linecap="round" stroke-linejoin="round"><path d="M6 15l6-6 6 6"/></svg>"##;

pub struct Assets;
impl AssetSource for Assets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        Ok(match path {
            "bar/mic.svg" => Some(Cow::Borrowed(MIC.as_bytes())),
            "bar/rec.svg" => Some(Cow::Borrowed(REC.as_bytes())),
            "bar/chev.svg" => Some(Cow::Borrowed(CHEV.as_bytes())),
            _ => None,
        })
    }
    fn list(&self, _path: &str) -> anyhow::Result<Vec<SharedString>> {
        Ok(vec!["bar/mic.svg".into(), "bar/rec.svg".into(), "bar/chev.svg".into()])
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum View {
    Idle,
    Hover,
    Menu,
    Rec,
    Proc,
}

#[derive(Clone, Copy, PartialEq)]
enum Tip {
    Mic,
    Nt,
    Chev,
}

// Elements carrying data-tip in bar.html. Pointer over several (nested) -> innermost wins.
#[derive(Clone, Copy)]
enum Part {
    Mic,
    Ntp,
    Nt,
    Chev,
}

pub struct Bar {
    backend: Backend,
    open: Open,
    data: Value,
    hover: bool,
    menu: bool,
    tip: Option<Tip>,
    over: [bool; 4], // pointer over Part::Mic, Ntp, Nt, Chev
    // waveform: level history (newest last) and the bar heights easing between ticks
    level: f32,
    levels: Vec<f32>,
    from: [f32; BARS],
    to: [f32; BARS],
    tick_at: Instant,
    // animations restart when the view changes, as the DOM did on re-render
    view: View,
    view_at: Instant,
    x: Option<X>,
    placed: Option<(u32, u32)>,
    // LILT_BAR_DEMO=hover|tip-mic|tip-nt|chev|menu|menu-nt|idle-nt|rec|rec-hf|proc
    // pins a view for screenshots against bar.html; unset in normal use.
    demo: Option<String>,
}

impl Bar {
    pub fn new(backend: Backend, open: Open, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut data = backend.snapshot();
        let demo = std::env::var("LILT_BAR_DEMO").ok();
        demo_data(demo.as_deref(), &mut data);
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(50)).await;
                let alive = this.update_in(cx, |this, window, cx| this.tick(window, cx));
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
        Self {
            backend,
            open,
            data,
            over: [false; 4],
            level: 0.0,
            levels: Vec::new(),
            from: [3.0; BARS],
            to: [3.0; BARS],
            tick_at: Instant::now(),
            view: View::Idle,
            view_at: Instant::now(),
            x: X::connect(),
            placed: None,
            hover: demo.is_some() && !matches!(demo.as_deref(), Some("idle-nt" | "rec" | "rec-hf" | "proc")),
            menu: matches!(demo.as_deref(), Some("menu" | "menu-nt")),
            tip: match demo.as_deref() {
                Some("tip-mic") => Some(Tip::Mic),
                Some("tip-nt") => Some(Tip::Nt),
                Some("chev") => Some(Tip::Chev),
                _ => None,
            },
            demo,
        }
    }

    fn recording(&self) -> Option<&str> {
        self.data["runtime"]["recording"].as_str()
    }
    fn notetaker(&self) -> bool {
        self.data["runtime"]["notetaker"].is_object()
    }

    fn view(&self) -> View {
        if self.recording().is_some() {
            View::Rec
        } else if self.data["runtime"]["processing"] == true {
            View::Proc
        } else if self.menu {
            View::Menu
        } else if self.hover {
            View::Hover
        } else {
            View::Idle
        }
    }

    // Window size per view, kept as small as possible so it never blocks clicks.
    fn size(&self, view: View) -> (u32, u32) {
        match view {
            View::Rec if self.recording() == Some("handsfree") => (230, 40),
            View::Rec => (190, 40),
            View::Proc => (110, 40),
            View::Menu => (260, 210),
            View::Hover => (300, 76),
            View::Idle => (76, 22),
        }
    }

    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let revision = self.data["runtime"]["revision"].as_u64().unwrap_or(0);
        let mut changed = false;
        if let Some(mut next) = self.backend.snapshot_if_changed(revision) {
            demo_data(self.demo.as_deref(), &mut next);
            self.data = next;
            changed = true;
        }
        // mouseleave can be missed when the window resizes under the pointer
        if self.hover && self.demo.is_none() && !window.is_window_hovered() {
            self.set_hover(false);
            changed = true;
        }
        if self.recording().is_some() {
            // bar.html: level is a decaying peak of the mic RMS; each 50 ms tick
            // pushes min(1, sqrt(level) * 2.2) and decays it by 0.6.
            let mic = match self.demo {
                Some(_) => 0.0, // silent, like the reference rendered without a microphone
                None => lilt::platform::microphone_level(),
            };
            self.level = mic.max(self.level * 0.53);
            self.levels.push((self.level.sqrt() * 2.2).min(1.0));
            self.level *= 0.6;
            if self.levels.len() > BARS {
                self.levels.remove(0);
            }
            self.from = self.heights();
            let pad = BARS - self.levels.len();
            for (i, h) in self.to.iter_mut().enumerate() {
                *h = 3.0 + if i < pad { 0.0 } else { self.levels[i - pad] } * 17.0;
            }
            self.tick_at = Instant::now();
            changed = true;
        } else if !self.levels.is_empty() {
            self.levels.clear();
            self.level = 0.0;
            self.from = [3.0; BARS];
            self.to = [3.0; BARS];
        }
        if changed {
            cx.notify();
        }
    }

    // Bar heights now: .wave i has `transition: height 60ms linear`.
    fn heights(&self) -> [f32; BARS] {
        let p = (self.tick_at.elapsed().as_secs_f32() / 0.06).min(1.0);
        let mut out = [0.0; BARS];
        for i in 0..BARS {
            out[i] = self.from[i] + (self.to[i] - self.from[i]) * p;
        }
        out
    }

    fn set_hover(&mut self, hover: bool) {
        self.hover = hover;
        if !hover {
            self.menu = false;
            self.tip = None;
            self.over = [false; 4];
        }
    }

    fn act(&mut self, act: &str, cx: &mut Context<Self>) {
        if act == "menu" {
            self.menu = !self.menu;
            self.tip = None;
            cx.notify();
            return;
        }
        self.menu = false;
        match act {
            "dictate" | "stop" => self.backend.dispatch(Action::ToggleRecording),
            "cancel" => self.backend.dispatch(Action::CancelRecording),
            "notetaker" => self.backend.dispatch(Action::ToggleNotetaker),
            "scratchpad" => (self.open)(Some("notes"), cx),
            "hub" => (self.open)(None, cx),
            _ => {}
        }
        cx.notify();
    }

    // bar.html's mouseover: the tip follows the innermost tipped element, and only
    // changes in the hover view (the open popover keeps it cleared).
    fn over(&mut self, part: Part, on: bool, cx: &mut Context<Self>) {
        self.over[part as usize] = on;
        if self.view() == View::Hover {
            let o = self.over;
            self.tip = if o[Part::Nt as usize] {
                Some(Tip::Nt)
            } else if o[Part::Chev as usize] || o[Part::Ntp as usize] {
                Some(Tip::Chev) // the pill itself counts as the chevron
            } else if o[Part::Mic as usize] {
                Some(Tip::Mic)
            } else {
                None
            };
        }
        cx.notify();
    }

    fn pills(&self, cx: &mut Context<Self>) -> AnyElement {
        let open = matches!(self.tip, Some(Tip::Nt) | Some(Tip::Chev)) || self.menu;
        let nt = self.notetaker();
        let key = self.data["runtime"]["hotkeyLabel"].as_str().unwrap_or("Right Alt").to_string();
        let mic_tip = (self.tip == Some(Tip::Mic)).then(|| tooltip("Dictate ", key));
        let nt_tip = (self.tip == Some(Tip::Nt))
            .then(|| tooltip(if nt { "Stop Notetaker " } else { "Start Notetaker " }, "Ctrl+Alt+M".into()));
        let pulse = pulse(self.view_at.elapsed().as_secs_f32());
        div()
            .flex()
            .gap(px(6.))
            .items_center()
            .child(
                div().relative().flex().children(mic_tip).child(
                    pill()
                        .id("mic")
                        .w(px(50.))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(0x222222)))
                        .child(icon("bar/mic.svg", 16., rgb(0xf2f2f2).into()))
                        .on_hover(cx.listener(|this, on: &bool, _, cx| this.over(Part::Mic, *on, cx)))
                        .on_click(cx.listener(|this, _, _, cx| this.act("dictate", cx))),
                ),
            )
            .child(
                div()
                    .relative()
                    .flex()
                    .w(px(52.))
                    .children(nt_tip)
                    .child(
                        pill()
                            .id("ntp")
                            .min_w(px(30.))
                            .bg(rgb(0x232323))
                            .when(open, |p| p.pr(px(6.)))
                            .on_hover(cx.listener(|this, on: &bool, _, cx| this.over(Part::Ntp, *on, cx)))
                            .child(
                                div()
                                    .id("nt")
                                    .size(px(28.))
                                    .rounded_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    // inset 1px ring when open; the border is always there so nothing shifts
                                    .border_1()
                                    .border_color(if open { rgba(0xffffff24) } else { rgba(0x00000000) })
                                    .when(open, |b| b.bg(rgb(0x333333)))
                                    .child(icon("bar/rec.svg", 16., rgb(0xf2f2f2).into()))
                                    .on_hover(cx.listener(|this, on: &bool, _, cx| this.over(Part::Nt, *on, cx)))
                                    .on_click(cx.listener(|this, _, _, cx| this.act("notetaker", cx))),
                            )
                            .when(open, |p| {
                                p.child(
                                    div()
                                        .id("chev")
                                        .w(px(16.))
                                        .h(px(28.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .child(icon(
                                            "bar/chev.svg",
                                            9.,
                                            if self.over[Part::Chev as usize] { rgb(0xffffff) } else { rgb(0x8d8d8d) }.into(),
                                        ))
                                        .on_hover(cx.listener(|this, on: &bool, _, cx| this.over(Part::Chev, *on, cx)))
                                        .on_click(cx.listener(|this, _, _, cx| this.act("menu", cx))),
                                )
                            }),
                    )
                    .child(
                        // status dot: teal, or red and pulsing while Notetaker records
                        // (top -3, left 21, 7 px, with a 1.5 px ring outside it)
                        div()
                            .absolute()
                            .top(px(-4.5))
                            .left(px(19.5))
                            .p(px(1.5))
                            .rounded_full()
                            .bg(rgb(if nt { 0xffe3e3 } else { 0xe9f6f1 }))
                            .when(nt, |d| d.opacity(pulse))
                            .child(div().size(px(7.)).rounded_full().bg(rgb(if nt { 0xff4d4d } else { 0x5cc0a8 }))),
                    ),
            )
            .into_any_element()
    }

    fn popover(&self, cx: &mut Context<Self>) -> AnyElement {
        let nt = self.notetaker();
        let button = |id: &'static str, label: &'static str, ghost: bool| {
            div()
                .id(id)
                .cursor_pointer()
                .px(px(14.))
                .py(px(7.))
                .rounded(px(8.))
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .bg(rgb(if ghost { 0x2c2c2c } else { 0xfdf9ea }))
                .text_color(rgb(if ghost { 0xeeeeee } else { 0x111111 }))
                .child(label)
        };
        let pop = div()
            .w(px(206.))
            .rounded(px(16.))
            .bg(rgb(0x1b1b1b))
            .pt(px(16.))
            .px(px(14.))
            .pb(px(14.))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(10.))
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(rgb(0xf2f2f2))
                    .child(if nt { "Notetaker is recording" } else { "Notetaker" }),
            )
            .child(
                button("pop-nt", if nt { "Stop Notetaker" } else { "Start Notetaker" }, false)
                    .on_click(cx.listener(|this, _, _, cx| this.act("notetaker", cx))),
            )
            .when(self.data["settings"]["scratchpadInBar"] == true, |p| {
                p.child(
                    button("pop-scratch", "Open Scratchpad", true)
                        .on_click(cx.listener(|this, _, _, cx| this.act("scratchpad", cx))),
                )
            })
            .child(button("pop-hub", "Open lilt", true).on_click(cx.listener(|this, _, _, cx| this.act("hub", cx))));
        ringed(pop, rgba(0xffffff1a), 1., 16.).shadow(vec![shadow(0., 10., 30., 0.45)]).into_any_element()
    }

    fn rec(&self, cx: &mut Context<Self>) -> AnyElement {
        let hands_free = self.recording() == Some("handsfree");
        let heights = self.heights();
        pill()
            .h(px(28.))
            .rounded(px(14.))
            .px(px(12.))
            .gap(px(8.))
            .when(hands_free, |p| {
                p.child(
                    div()
                        .id("cancel")
                        .size(px(18.))
                        .ml(px(-6.))
                        .rounded_full()
                        .bg(rgb(0x333333))
                        .text_color(rgb(0xdddddd))
                        .text_size(px(13.))
                        .font_family("DejaVu Sans") // the fallback Chromium used for ✕
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .child("✕")
                        .on_click(cx.listener(|this, _, _, cx| this.act("cancel", cx))),
                )
            })
            // .wave: 18 bars 2.5 px wide, 2 px apart, centred in 20 px. Painted directly
            // because layout would round each 2.5 px bar to 2 or 3 px.
            .child(
                gpui::canvas(
                    |_, _, _| {},
                    move |b, _, window, _| {
                        for (i, h) in heights.iter().enumerate() {
                            let at = point(b.origin.x + px(i as f32 * 4.5), b.origin.y + px((20. - h) / 2.));
                            window.paint_quad(
                                gpui::fill(gpui::Bounds::new(at, gpui::size(px(2.5), px(*h))), rgb(0xffffff))
                                    .corner_radii(px(1.25)),
                            );
                        }
                    },
                )
                .w(px(BARS as f32 * 4.5 - 2.))
                .h(px(20.)),
            )
            .when(hands_free, |p| {
                p.child(
                    div()
                        .id("stop")
                        .size(px(18.))
                        .mr(px(-6.))
                        .rounded_full()
                        .bg(rgb(0xff4d4d))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .child(div().size(px(6.)).rounded(px(1.5)).bg(rgb(0xffffff)))
                        .on_click(cx.listener(|this, _, _, cx| this.act("stop", cx))),
                )
            })
            .into_any_element()
    }

    fn processing(&self) -> AnyElement {
        let t = self.view_at.elapsed().as_secs_f32();
        pill()
            .h(px(28.))
            .rounded(px(14.))
            .px(px(14.))
            .gap(px(4.))
            .children([0.0, 0.15, 0.3].map(|delay| {
                let (opacity, dy) = bounce(t, delay);
                // translateY: offset without moving the other dots
                div().relative().top(px(dy)).size(px(5.)).rounded_full().bg(rgb(0xffffff)).opacity(opacity)
            }))
            .into_any_element()
    }

    fn idle(&self) -> AnyElement {
        let nt = self.notetaker();
        // .idle is content-box in CSS: 34x6 inside a 1 px border, 36x8 overall.
        // The dot sits at top 0 / right -10 of its padding box.
        div()
            .relative()
            .w(px(36.))
            .h(px(8.))
            .child(
                div()
                    .size_full()
                    .rounded(px(4.))
                    .bg(rgba(0x6e6e6ecc))
                    .border_1()
                    .border_color(rgba(0xffffff73)),
            )
            .when(nt, |d| {
                d.child(
                    div()
                        .absolute()
                        .right(px(-9.))
                        .top(px(1.))
                        .size(px(6.))
                        .rounded_full()
                        .bg(rgb(0xff4d4d))
                        .opacity(pulse(self.view_at.elapsed().as_secs_f32())),
                )
            })
            .into_any_element()
    }

    // Resize and re-anchor the window for a view, as main.js placeBar() did.
    fn place(&mut self, size: (u32, u32), scale: f32) {
        if self.placed == Some(size) {
            return;
        }
        if let Some(x) = self.x.as_mut()
            && x.place(size, scale).is_some()
        {
            self.placed = Some(size);
        }
    }
}

impl Render for Bar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = self.view();
        if view != self.view {
            self.view = view;
            self.view_at = Instant::now();
        }
        self.place(self.size(view), window.scale_factor());
        let animating = match view {
            View::Rec => self.tick_at.elapsed() < Duration::from_millis(60),
            View::Proc => true,
            View::Idle | View::Hover | View::Menu => self.notetaker(),
        };
        if animating {
            window.request_animation_frame();
        }
        let body: Vec<AnyElement> = match view {
            View::Idle => vec![self.idle()],
            View::Hover => vec![self.pills(cx)],
            View::Menu => vec![self.popover(cx), self.pills(cx)],
            View::Rec => vec![self.rec(cx)],
            View::Proc => vec![self.processing()],
        };
        div()
            .id("bar")
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_end()
            .pb(px(4.))
            .gap(px(6.))
            .font_family("Figtree Bar") // static weights; see fonts/FigtreeBar-*.ttf
            .text_size(px(12.))
            .line_height(gpui::relative(1.2)) // Figtree's `normal`: (950 + 250) / 1000
            .font_weight(FontWeight::MEDIUM)
            .text_color(rgb(0xffffff))
            .on_hover(cx.listener(|this, on: &bool, _, cx| {
                if this.hover != *on {
                    this.set_hover(*on);
                    cx.notify();
                }
            }))
            .children(body)
    }
}

// .pill: 30 px tall, #161616, 1 px white/20% border, soft drop shadow, contents centred.
fn pill() -> gpui::Div {
    div()
        .h(px(30.))
        .rounded(px(15.))
        .bg(rgb(0x161616))
        .border_1()
        .border_color(rgba(0xffffff33))
        .shadow(vec![shadow(0., 4., 14., 0.3)])
        .flex()
        .items_center()
        .justify_center()
        .text_color(rgb(0xf2f2f2))
}

fn icon(path: &'static str, size: f32, color: Hsla) -> impl IntoElement {
    svg().path(path).size(px(size)).flex_none().text_color(color)
}

// .tip: black bubble 6 px above its pill, centred on it, with the key in bold.
fn tooltip(label: &'static str, key: String) -> AnyElement {
    div()
        .absolute()
        .bottom(px(36.))
        .left(px(-150.))
        .right(px(-150.))
        .flex()
        .justify_center()
        .child(ringed(
            div()
                .flex()
                .flex_none()
                .bg(rgb(0x000000))
                .text_color(rgb(0xffffff))
                .px(px(12.))
                .py(px(5.))
                .rounded(px(14.))
                .text_size(px(14.))
                .line_height(px(18.))
                .font_weight(FontWeight::MEDIUM)
                .whitespace_nowrap()
                .child(label)
                .child(div().font_weight(FontWeight::BOLD).child(key)),
            rgba(0xffffff1f),
            1.,
            14.,
        ))
        .into_any_element()
}

fn shadow(x: f32, y: f32, blur: f32, alpha: f32) -> BoxShadow {
    BoxShadow {
        color: gpui::black().opacity(alpha),
        offset: point(px(x), px(y)),
        blur_radius: px(blur),
        spread_radius: px(0.),
    }
}

// box-shadow: 0 0 0 Wpx COLOR, a ring outside the box that takes no layout space.
// GPUI drops spread shadows without blur, so the ring is a backing layer W px
// larger on each side, pulled back by a negative margin.
fn ringed(el: impl IntoElement, color: gpui::Rgba, w: f32, radius: f32) -> gpui::Div {
    div().m(px(-w)).p(px(w)).rounded(px(radius + w)).bg(color).child(el)
}

// CSS cubic-bezier(x1, y1, x2, y2) evaluated at progress x.
fn bezier(x1: f32, y1: f32, x2: f32, y2: f32, x: f32) -> f32 {
    let curve = |a: f32, b: f32, t: f32| 3. * a * t * (1. - t).powi(2) + 3. * b * t * t * (1. - t) + t.powi(3);
    let (mut lo, mut hi) = (0.0_f32, 1.0_f32);
    for _ in 0..24 {
        let mid = (lo + hi) / 2.;
        if curve(x1, x2, mid) < x { lo = mid } else { hi = mid }
    }
    curve(y1, y2, (lo + hi) / 2.)
}

// Two-keyframe loop: `a` at 0% and 100%, `b` at 50%, eased per half.
fn swing(phase: f32, a: f32, b: f32, ease: (f32, f32, f32, f32)) -> f32 {
    let (half, from, to) = if phase < 0.5 { (phase * 2., a, b) } else { ((phase - 0.5) * 2., b, a) };
    from + (to - from) * bezier(ease.0, ease.1, ease.2, ease.3, half)
}

// @keyframes pulse { 50% { opacity: .35 } } over 1.4 s, timing `ease`.
fn pulse(t: f32) -> f32 {
    swing((t / 1.4).fract(), 1.0, 0.35, (0.25, 0.1, 0.25, 1.0))
}

// @keyframes dots: opacity .3 -> 1 and up 3 px at 50%, 1 s ease-in-out, after `delay`.
fn bounce(t: f32, delay: f32) -> (f32, f32) {
    if t < delay {
        return (1.0, 0.0); // before an animation-delay the dot shows its own style
    }
    let phase = (t - delay).fract();
    let ease = (0.42, 0.0, 0.58, 1.0);
    (swing(phase, 0.3, 1.0, ease), swing(phase, 0.0, -3.0, ease))
}

fn demo_data(demo: Option<&str>, data: &mut Value) {
    let rt = &mut data["runtime"];
    match demo {
        Some("rec") => rt["recording"] = "hold".into(),
        Some("rec-hf") => rt["recording"] = "handsfree".into(),
        Some("proc") => rt["processing"] = true.into(),
        Some("idle-nt" | "menu-nt") => rt["notetaker"] = serde_json::json!({ "startedAt": 0 }),
        _ => {}
    }
}

/// The bar window's starting place: idle size, bottom-centred on the primary monitor.
pub fn initial_bounds(cx: &App) -> gpui::Bounds<Pixels> {
    let (w, h) = (76., 22.);
    match X::connect().and_then(|x| x.primary()) {
        Some((mx, my, mw, mh)) => gpui::Bounds::new(
            point(px(mx as f32 + (mw as f32 - w) / 2.), px(my as f32 + mh as f32 - h - 8.)),
            gpui::size(px(w), px(h)),
        ),
        None => gpui::Bounds::centered(None, gpui::size(px(w), px(h)), cx),
    }
}

// A second X connection: GPUI 0.2.2 can resize its X11 windows but not move them,
// and does not expose their ids, so the bar finds its own window by pid and title.
struct X {
    conn: RustConnection,
    root: u32,
    id: Option<u32>,
}

impl X {
    fn connect() -> Option<Self> {
        let (conn, screen) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots.get(screen)?.root;
        Some(Self { conn, root, id: None })
    }

    // Primary RandR monitor: x, y, width, height.
    fn primary(&self) -> Option<(i32, i32, u32, u32)> {
        let monitors = self.conn.randr_get_monitors(self.root, true).ok()?.reply().ok()?.monitors;
        let m = monitors.iter().find(|m| m.primary).or(monitors.first())?;
        Some((m.x as i32, m.y as i32, m.width as u32, m.height as u32))
    }

    // Our own top-level window with this WM_NAME.
    fn own(&self, title: &str) -> Option<u32> {
        let pid_atom = self.conn.intern_atom(true, b"_NET_WM_PID").ok()?.reply().ok()?.atom;
        let pid = std::process::id();
        for w in self.conn.query_tree(self.root).ok()?.reply().ok()?.children {
            let name = self.conn.get_property(false, w, AtomEnum::WM_NAME, AtomEnum::ANY, 0, 64).ok()?.reply().ok()?;
            if name.value != title.as_bytes() {
                continue;
            }
            let owner = self.conn.get_property(false, w, pid_atom, AtomEnum::CARDINAL, 0, 1).ok()?.reply().ok()?;
            if owner.value32().and_then(|mut v| v.next()) == Some(pid) {
                return Some(w);
            }
        }
        None
    }

    fn find(&mut self) -> Option<u32> {
        if self.id.is_some() {
            return self.id;
        }
        let w = self.own(TITLE)?;
        // As in bar.html's Electron window, the bar is an unmanaged overlay:
        // dwm-rs keeps override-redirect windows on top and never focuses or
        // borders them. Managed, it got the focus border on hover.
        // Override-redirect only takes effect on map, so remap it.
        self.conn.unmap_window(w).ok()?;
        self.conn
            .change_window_attributes(w, &ChangeWindowAttributesAux::new().override_redirect(1u32))
            .ok()?;
        self.conn.map_window(w).ok()?;
        self.id = Some(w);
        self.id
    }

    fn place(&mut self, (w, h): (u32, u32), scale: f32) -> Option<()> {
        let id = self.find()?;
        let (mx, my, mw, mh) = self.primary()?;
        let (w, h) = ((w as f32 * scale).round() as u32, (h as f32 * scale).round() as u32);
        let gap = (8. * scale).round() as i32;
        let aux = ConfigureWindowAux::new()
            .x(mx + (mw as i32 - w as i32) / 2)
            .y(my + mh as i32 - h as i32 - gap)
            .width(w)
            .height(h)
            // dwm-rs gave the window its border width while it managed it, and
            // the X server keeps drawing that border after it is unmanaged.
            .border_width(0);
        self.conn.configure_window(id, &aux).ok()?;
        self.conn.flush().ok()
    }
}

/// Show or hide the hub window. bar.html's Electron hub hid on close and the
/// tray or bar brought it back; GPUI 0.2.2 can only minimize, which dwm-rs
/// ignores, so the hub is unmapped and mapped here.
pub fn show_hub(show: bool) {
    let Some(x) = X::connect() else { return };
    let Some(w) = x.own("lilt") else { return };
    let _ = if show { x.conn.map_window(w) } else { x.conn.unmap_window(w) };
    let _ = x.conn.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn easing_matches_css() {
        assert!((bezier(0.25, 0.1, 0.25, 1.0, 0.0)).abs() < 1e-3);
        assert!((bezier(0.25, 0.1, 0.25, 1.0, 1.0) - 1.0).abs() < 1e-3);
        assert!((bezier(0.42, 0.0, 0.58, 1.0, 0.5) - 0.5).abs() < 1e-3); // ease-in-out is symmetric
        assert!((pulse(0.7) - 0.35).abs() < 1e-3); // 50% of 1.4 s
        assert!((pulse(0.0) - 1.0).abs() < 1e-3);
        assert_eq!(bounce(0.1, 0.15), (1.0, 0.0));
        let (o, dy) = bounce(0.5, 0.0);
            assert!((o - 1.0).abs() < 1e-3 && (dy + 3.0).abs() < 1e-3);
    }
}
