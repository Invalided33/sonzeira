//! The window on Windows and Android, each drawn with what the system has for
//! that: Direct3D 11, or OpenGL ES.
//!
//! eframe does this elsewhere, with OpenGL. On Windows, the driver for that
//! takes much more memory and keeps some for every thread of the app, and
//! computers without a driver of their own have no OpenGL at all. On a phone,
//! the music goes on for hours without a window, and eframe would keep all that
//! the driver has for it. It also hands over each part of a page on its own.
//!
//! Nothing is drawn as long as nothing changes. While the window is hidden or
//! minimized, only the logic of the app goes on.

#[cfg(windows)]
mod direct3d;
mod frame;
#[cfg(target_os = "android")]
mod opengl;

use crate::app::EsoundApp;
#[cfg(windows)]
use crate::tray;
use anyhow::Result;
#[cfg(windows)]
use direct3d::Painter;
use egui::epaint::ImageDelta;
use egui::{
    Context, FullOutput, LogicOutput, RawInput, TextureId, TextureOptions, TexturesDelta,
    ViewportCommand, ViewportId,
};
use egui_system_font_provider::SystemFontProvider;
#[cfg(windows)]
use egui_winit::accesskit_winit;
use egui_winit::{ActionRequested, State};
use frame::Frame;
#[cfg(target_os = "android")]
use opengl::Painter;
use std::sync::Arc;
use std::time::{Duration, Instant};
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, PM_QS_POSTMESSAGE, PM_REMOVE, PeekMessageW, WM_TIMER,
};
use winit::application::ApplicationHandler;
use winit::event::{StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
#[cfg(target_os = "android")]
use winit::platform::android::EventLoopBuilderExtAndroid as _;
use winit::window::{Window, WindowId};

/// The least time between two rounds of the logic while nobody looks.
const OUT_OF_SIGHT: Duration = Duration::from_millis(100);

enum News {
    /// egui wants to draw again at this time. The number is that of the last
    /// round when it said so.
    Repaint(Instant, u64),
    #[cfg(windows)]
    Reader(accesskit_winit::Event),
}

#[cfg(windows)]
impl From<accesskit_winit::Event> for News {
    fn from(event: accesskit_winit::Event) -> Self {
        Self::Reader(event)
    }
}

/// Open the window, and return when it is closed for good.
pub fn run(
    builder: egui::ViewportBuilder,
    #[cfg(target_os = "android")] phone: android_activity::AndroidApp,
    open: impl FnOnce(&Context) -> EsoundApp,
) -> Result<()> {
    let mut events = EventLoop::with_user_event();
    #[cfg(target_os = "android")]
    events.with_android_app(phone);
    let events = events.build()?;
    let ctx = Context::default();
    ctx.add_font_provider(Arc::new(SystemFontProvider::new()));
    let mut runner = Runner {
        ctx,
        builder,
        open: Some(open),
        news: events.create_proxy(),
        shown: None,
        result: Ok(()),
    };
    events.run_app(&mut runner)?;
    runner.result
}

struct Runner<F> {
    ctx: Context,
    builder: egui::ViewportBuilder,
    open: Option<F>,
    news: EventLoopProxy<News>,
    shown: Option<Shown>,
    result: Result<()>,
}

struct Shown {
    app: EsoundApp,
    ctx: Context,
    /// Only missing while the graphics card is opened again, and on Android as
    /// long as there is no window.
    painter: Option<Painter>,
    state: State,
    window: Arc<Window>,
    info: egui::ViewportInfo,
    /// What the app wants besides changes of the window.
    asked: Vec<ActionRequested>,
    /// When to draw or think again.
    next: Option<Instant>,
    /// Not before this, see `after`.
    #[cfg(windows)]
    free: Instant,
    /// What came while nothing was drawn.
    input: RawInput,
    /// Keeps its memory for the next one while the window can be seen.
    frame: Frame,
    /// What is new among them, and what is not needed any more.
    pictures: TexturesDelta,
    /// The window opens with the first frame, or it would be white until then.
    is_first: bool,
    closed: bool,
}

impl<F: FnOnce(&Context) -> EsoundApp> Runner<F> {
    fn start(&mut self, events: &ActiveEventLoop) -> Result<()> {
        let Some(open) = self.open.take() else {
            return Ok(());
        };
        let ctx = self.ctx.clone();
        let builder = self.builder.clone().with_visible(false);
        let window = egui_winit::create_window(&ctx, events, &builder)?;
        #[cfg(windows)]
        tray::set_icons(direct3d::name(&window)?.0);
        let painter = Painter::new(&window)?;
        let state = State::new(
            ctx.clone(),
            ViewportId::ROOT,
            events,
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(painter.largest()),
        );
        let news = self.news.clone();
        ctx.set_request_repaint_callback(move |info| {
            let when = Instant::now() + info.delay;
            // Nobody listens any more when the window is about to go.
            let _ = news.send_event(News::Repaint(when, info.current_cumulative_pass_nr));
        });
        let mut info = egui::ViewportInfo::default();
        egui_winit::update_viewport_info(&mut info, &ctx, &window, true);
        let mut shown = Shown {
            app: open(&ctx),
            ctx,
            painter: Some(painter),
            state,
            window: Arc::new(window),
            info,
            asked: Vec::new(),
            next: None,
            #[cfg(windows)]
            free: Instant::now(),
            input: RawInput::default(),
            frame: Frame::default(),
            pictures: TexturesDelta::default(),
            is_first: true,
            closed: false,
        };
        #[cfg(windows)]
        (shown.state).init_accesskit(events, &shown.window, self.news.clone());
        shown.frame(events)?;
        self.shown = Some(shown);
        Ok(())
    }

    /// Do something with the window, and then sleep until there is more to do.
    fn with(&mut self, events: &ActiveEventLoop, act: impl FnOnce(&mut Shown) -> Result<()>) {
        let Some(shown) = &mut self.shown else {
            return;
        };
        let done = act(shown).and_then(|()| shown.keep_time(events));
        if done.is_err() || shown.closed {
            self.result = done;
            self.leave();
            events.exit();
        }
    }

    fn leave(&mut self) {
        if let Some(mut shown) = self.shown.take() {
            shown.ctx.on_exit();
            shown.app.end();
            shown.pictures.clear();
        }
    }
}

impl<F: FnOnce(&Context) -> EsoundApp> ApplicationHandler<News> for Runner<F> {
    /// There is a window. On Android, it comes again whenever the app does.
    fn resumed(&mut self, events: &ActiveEventLoop) {
        #[cfg(target_os = "android")]
        if self.shown.is_some() {
            return self.with(events, |shown| {
                shown.open_card()?;
                shown.frame(events)
            });
        }
        self.result = self.start(events);
        if self.result.is_err() {
            events.exit();
        }
    }

    /// Android takes the window away before this returns.
    #[cfg(target_os = "android")]
    fn suspended(&mut self, _: &ActiveEventLoop) {
        if let Some(shown) = &mut self.shown {
            shown.put_away();
        }
    }

    fn new_events(&mut self, events: &ActiveEventLoop, _: StartCause) {
        self.with(events, |_| Ok(()));
    }

    fn user_event(&mut self, events: &ActiveEventLoop, news: News) {
        self.with(events, |shown| match news {
            News::Repaint(when, round) => {
                // Otherwise it has been drawn since.
                let now = shown.ctx.cumulative_pass_nr();
                if now == round || now == round + 1 {
                    shown.repaint_at(when);
                }
                Ok(())
            }
            #[cfg(windows)]
            News::Reader(event) => shown.follow_reader(events, event.window_event),
        });
    }

    fn window_event(&mut self, events: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        self.with(events, |shown| shown.follow(events, &event));
    }

    /// The computer is shutting down, or the window is closed.
    fn exiting(&mut self, _: &ActiveEventLoop) {
        self.leave();
    }
}

/// When the next frame may begin if this one begins now. `rate` is how many
/// pictures the monitor shows in a second.
///
/// The card holds back whoever draws faster than that, but not while the monitor
/// is off or other windows cover this one. An animation would take all that a
/// processor has.
#[cfg(windows)]
fn after(free: Instant, now: Instant, rate: f32) -> Instant {
    // Windows rounds the rate, and nothing may wait for this while the monitor
    // is on.
    let one = Duration::from_secs(1).div_f32(rate + 1.0);
    // One is on the screen, one waits, and one is being drawn.
    (free + one).max(now - one)
}

/// Let Windows do what it has to do in this thread at a set time.
///
/// It would wait until there is nothing to draw, and so for the end of an
/// animation. A page that goes on after the fingers have left the touchpad
/// would stop at once, and jump in the end. winit may do this itself one day
/// (its pull request 4859).
#[cfg(windows)]
fn run_timers() {
    let mut due = MSG::default();
    // SAFETY: both only use `due` during the call. What happens to the window
    // meanwhile is kept until the app has time for it.
    unsafe {
        let kind = PM_REMOVE | PM_QS_POSTMESSAGE;
        while PeekMessageW(&mut due, std::ptr::null_mut(), WM_TIMER, WM_TIMER, kind) != 0 {
            DispatchMessageW(&due);
        }
    }
}

impl Shown {
    fn is_out_of_sight(&self) -> bool {
        self.window.is_visible() == Some(false) || self.window.is_minimized() == Some(true)
    }

    fn repaint_at(&mut self, when: Instant) {
        let when = if self.is_out_of_sight() {
            when.max(Instant::now() + OUT_OF_SIGHT)
        } else {
            when
        };
        self.next = Some(self.next.map_or(when, |next| next.min(when)));
    }

    /// Do what is due, and say when to wake up.
    fn keep_time(&mut self, events: &ActiveEventLoop) -> Result<()> {
        #[cfg(windows)]
        if let Some(next) = &mut self.next {
            *next = self.free.max(*next);
        }
        if self.next.is_some_and(|next| next <= Instant::now()) {
            self.next = None;
            if self.is_out_of_sight() {
                // Windows does not ask such a window to draw.
                self.frame(events)?;
            } else {
                #[cfg(windows)]
                run_timers();
                self.window.request_redraw();
            }
        }
        events.set_control_flow(self.next.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
        Ok(())
    }

    fn follow(&mut self, events: &ActiveEventLoop, event: &WindowEvent) -> Result<()> {
        match event {
            WindowEvent::RedrawRequested => return self.frame(events),
            WindowEvent::Occluded(occluded) => self.info.occluded = Some(*occluded),
            #[cfg(target_os = "android")]
            WindowEvent::KeyboardInput { event, .. } => crate::media_session::press(event),
            WindowEvent::CloseRequested => {
                self.info.events.push(egui::ViewportEvent::Close);
                self.ctx.request_repaint();
            }
            _ => {}
        }
        let answer = self.state.on_window_event(&self.window, event);
        if let WindowEvent::Resized(_) = event {
            // Another size may be on its way. A minimized window has none.
            let size = self.window.inner_size();
            if size.width > 0 && size.height > 0 {
                // Whoever drags the edge wants to see it now.
                return self.frame(events);
            }
        }
        if answer.repaint {
            self.next = Some(Instant::now());
        }
        Ok(())
    }

    /// A screen reader comes, wants something, or goes.
    #[cfg(windows)]
    fn follow_reader(
        &mut self,
        events: &ActiveEventLoop,
        event: accesskit_winit::WindowEvent,
    ) -> Result<()> {
        match event {
            accesskit_winit::WindowEvent::InitialTreeRequested => {
                self.ctx.enable_accesskit();
                return self.frame(events);
            }
            accesskit_winit::WindowEvent::ActionRequested(request) => {
                self.state.on_accesskit_action_request(request);
                self.next = Some(Instant::now());
            }
            accesskit_winit::WindowEvent::AccessibilityDeactivated => {
                self.ctx.disable_accesskit();
            }
        }
        Ok(())
    }

    fn frame(&mut self, events: &ActiveEventLoop) -> Result<()> {
        // Whatever wants another one says so again.
        self.next = None;
        if self.painter.is_none() {
            return Ok(());
        }
        egui_winit::update_viewport_info(&mut self.info, &self.ctx, &self.window, false);
        let new = self.state.take_egui_input(&self.window);
        self.input.append(new);
        // Up to Android 9, the window goes before the app hears of it. The size
        // of such a window is an error below zero, and would become a page
        // without an end, with every cover there is.
        if i32::try_from(self.window.inner_size().width).is_err() {
            return Ok(());
        }
        let mut input = std::mem::take(&mut self.input);
        input.viewports = std::iter::once((ViewportId::ROOT, self.info.clone())).collect();
        self.app.before(&self.ctx, &mut input);
        let closes = input.viewport().close_requested();
        let is_painted = self.is_first
            || self.info.visible() != Some(false)
            || self.asked.iter().any(ActionRequested::wants_paint);

        let (output, commands) = if is_painted {
            #[cfg(windows)]
            {
                // Windows says 0 or 1 if it does not know.
                let rate = self.info.monitor_refresh_rate.filter(|rate| *rate > 1.0);
                self.free = after(self.free, Instant::now(), rate.unwrap_or(60.0));
            }
            let mut output = self.ctx.run_ui(input, |ui| {
                self.app.logic(ui.ctx());
                self.app.ui(ui);
            });
            let window = output.viewport_output.get_mut(&ViewportId::ROOT);
            let commands = window.map(|window| std::mem::take(&mut window.commands));
            let platform = std::mem::take(&mut output.platform_output);
            self.asked.clear();
            self.paint(output)?;
            (platform, commands)
        } else {
            let LogicOutput {
                platform_output,
                mut viewport_commands,
            } = self.ctx.run_logic(&input, |ctx| self.app.logic(ctx));
            // Nobody has looked at the input, so it stays for the next page.
            self.input = input;
            (platform_output, viewport_commands.remove(&ViewportId::ROOT))
        };
        #[cfg(windows)]
        if self.app.has_let_go()
            && let Some(painter) = &mut self.painter
        {
            painter.rest()?;
            self.frame = Frame::default();
        }
        self.info.events.clear();
        self.state
            .handle_platform_output_with_event_loop(&self.window, events, output);
        let commands = commands.unwrap_or_default();
        self.closed |= closes && !commands.contains(&ViewportCommand::CancelClose);
        let window = &self.window;
        egui_winit::process_viewport_commands(
            &self.ctx,
            &mut self.info,
            commands,
            window,
            &mut self.asked,
        );
        Ok(())
    }

    fn paint(&mut self, output: FullOutput) -> Result<()> {
        self.pictures.append(output.textures_delta);
        // Neither a minimized window nor a hidden one has anything to show, but
        // their pictures have to come and go too.
        self.frame.size = self.window.inner_size().into();
        self.frame.pixels_per_point = output.pixels_per_point;
        let has_room = !self.frame.size.contains(&0);
        if has_room {
            self.frame.fill(&self.ctx, output.shapes);
        }
        let is_drawn = has_room && (self.is_first || !self.frame.parts.is_empty());
        if let Err(error) = self.show(is_drawn) {
            log::warn!("start again with the graphics card: {error:#}");
            self.open_card()?;
            self.ctx.request_repaint();
        }
        if std::mem::take(&mut self.is_first) {
            self.window.set_visible(true);
        }
        Ok(())
    }

    /// Hand over what is new, and take away what is not needed any more.
    fn show(&mut self, is_drawn: bool) -> Result<()> {
        let Some(painter) = &mut self.painter else {
            return Ok(());
        };
        #[expect(clippy::iter_over_hash_type)] // They have nothing in common.
        for (id, changes) in self.pictures.set.drain() {
            for change in changes {
                painter.set_picture(id, &change)?;
            }
        }
        if is_drawn {
            let background = crate::theme::BG.to_normalized_gamma_f32();
            painter.draw(background, &self.frame)?;
            painter.show()?;
        }
        #[expect(clippy::iter_over_hash_type)] // They have nothing in common.
        for id in self.pictures.free.drain() {
            painter.let_go(id);
        }
        Ok(())
    }

    /// Begin again with the graphics card, which has none of the pictures.
    fn open_card(&mut self) -> Result<()> {
        self.pictures.clear();
        // A window takes no second one.
        self.painter = None;
        match Painter::new(&self.window) {
            Ok(painter) => self.painter = Some(painter),
            // The window of a phone may be about to go. The music goes on, and
            // the next window begins with this as well.
            Err(error) if cfg!(target_os = "android") => {
                log::warn!("nothing to draw on: {error:#}");
                return Ok(());
            }
            Err(error) => return Err(error),
        }
        // egui only tells what is new among the letters.
        let letters = self.ctx.fonts(|fonts| fonts.image());
        let letters = ImageDelta::full(letters, TextureOptions::LINEAR);
        self.pictures.push(TextureId::default(), letters);
        self.app.start_afresh(&self.ctx);
        Ok(())
    }

    /// Whatever was only for the window goes with it, and with the painter all
    /// that the driver has for it. The system itself does the same with an app
    /// that it draws, ten seconds later.
    #[cfg(target_os = "android")]
    fn put_away(&mut self) {
        self.painter = None;
        self.frame = Frame::default();
        self.pictures.clear();
        self.next = None;
        self.app.put_away(&self.ctx);
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer};

    /// Many monitors show 59.94 pictures in a second, and Windows says 59.
    const ONE: Duration = Duration::from_nanos(16_683_333);

    /// Draw a hundred frames as fast as possible. `card` takes a frame at a time
    /// and says when the next one may follow. Returns how long all of them took,
    /// and how much of that the app held them back.
    fn draw(mut card: impl FnMut(Duration) -> Duration) -> [Duration; 2] {
        let start = Instant::now() + ONE * 3;
        let (mut free, mut now) = (start - ONE * 3, start);
        let mut held = Duration::ZERO;
        for _ in 0..100 {
            held += free.saturating_duration_since(now);
            now = now.max(free);
            free = after(free, now, 59.0);
            let drawn = now - start + Duration::from_micros(500);
            now = start + card(drawn);
        }
        [now - start, held]
    }

    #[test]
    fn the_monitor_sets_the_pace_or_else_the_clock_does() {
        for phase in 1..=10 {
            // It has its next picture so long after the animation begins.
            let first = ONE * phase / 10;
            let mut shown = Duration::ZERO;
            let [took, held] = draw(|drawn| {
                // One frame may wait until the last one is on the screen.
                let next = drawn.max(shown);
                let pictures = (next + ONE - first).as_nanos() / ONE.as_nanos();
                shown = first + ONE * pictures as u32;
                next
            });
            assert_eq!(held, Duration::ZERO, "{phase}");
            assert!(took > ONE * 97 && took < ONE * 100, "{took:?}");
        }
        // Nobody sees the window, and the card takes whatever comes.
        let [took, held] = draw(|drawn| drawn);
        assert!(took > ONE * 95 && took < ONE * 100, "{took:?}");
        assert!(held > ONE * 90);
    }

    #[test]
    fn timers_do_not_wait_until_there_is_nothing_to_draw() {
        thread_local!(static RUNS: Cell<u32> = const { Cell::new(0) });
        unsafe extern "system" fn run(_: HWND, _: u32, _: usize, _: u32) {
            RUNS.set(RUNS.get() + 1);
        }
        // Like that of the touchpad, it belongs to no window.
        // SAFETY: the timer is gone before this returns.
        let timer = unsafe { SetTimer(null_mut(), 0, 10, Some(run)) };
        run_timers();
        assert_eq!(RUNS.get(), 0);
        std::thread::sleep(Duration::from_millis(50));
        run_timers();
        assert_eq!(RUNS.get(), 1);
        // SAFETY: as above.
        unsafe { KillTimer(null_mut(), timer) };
    }
}
