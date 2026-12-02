#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

mod avatar;
mod desktop;
mod preferences;
mod reactor;
mod theme;
mod timer;
mod ui;
mod ui_shortcuts;

use std::{cell::Cell, time::Duration};

use avatar::Avatar;
use desktop::{Cue, Desktop, DesktopAction};
use preferences::{ActivityLog, Preferences, PreferencesStore};
use rune::{
    App, AppHandle, AppSpec, Key, KeyEvent, LiveRegion, Mods, Tx, WindowHandle, WindowOptions,
};
use theme::{Theme, bundled_themes, load_themes, selected_theme};
use timer::{Phase, Status, Timer, TimerConfig, TimerEvent};
use ui_shortcuts::Shortcuts;

const SIZE: (f32, f32) = (432.0, 620.0);
const TITLEBAR_HEIGHT: f32 = 46.0;
const FRAME_INTERVAL: f64 = 1.0 / 30.0;
const CELEBRATION_SECONDS: f64 = 5.0;
const FONTS: &[&[u8]] = &[
    include_bytes!("../static/fonts/Lato-Regular.ttf"),
    include_bytes!("../static/fonts/RobotoMono-Light.ttf"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Timer,
    Options,
    Themes,
    Avatars,
    About,
}

#[derive(Clone, Copy)]
enum TimerAction {
    Toggle,
    Start { phase_id: u64 },
    Resume { phase_id: u64 },
    Pause { phase_id: u64 },
    Reset,
    Skip,
    SkipPhase { phase_id: u64 },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreferenceChange {
    Update,
    ResetTimerDefaults,
}

struct State {
    prefs: Preferences,
    store: Option<PreferencesStore>,
    activity: Option<ActivityLog>,
    themes: Vec<Theme>,
    timer: Timer,
    phase_id: u64,
    desktop: Desktop,
    window: Option<WindowHandle>,
    window_visible: bool,
    always_on_top: Option<bool>,
    app: Option<AppHandle<Self>>,
    shortcuts: Shortcuts,
    drawer: Option<Page>,
    drawer_opener: &'static str,
    last_page: Page,
    range_draft: Option<(ui::RangeSetting, u32)>,
    volume_popup: Option<f64>,
    last_volume: u32,
    save_error: Option<String>,
    last_clock: f64,
    visual_time: f32,
    visual_clock: f64,
    impact: f32,
    celebration_started: Option<f64>,
    system_reduced_motion: Cell<bool>,
    headless: bool,
    pilot_only: bool,
}

fn timer_config(prefs: &Preferences) -> TimerConfig {
    TimerConfig::from_minutes(
        prefs.time_work,
        prefs.time_short_break,
        prefs.time_long_break,
        prefs.work_rounds,
        prefs.auto_start_work_timer,
        prefs.auto_start_break_timer,
    )
}

impl State {
    fn new(headless: bool, app: Option<AppHandle<Self>>) -> Self {
        let mut save_error = None;
        let (store, prefs) = if headless {
            (None, Preferences::default())
        } else {
            match PreferencesStore::discover() {
                Ok(store) => {
                    let prefs = store.load().unwrap_or_else(|error| {
                        save_error = Some(format!("Could not load preferences. {error}"));
                        Preferences::default()
                    });
                    (Some(store), prefs)
                }
                Err(error) => {
                    save_error = Some(format!("Could not locate preferences. {error}"));
                    (None, Preferences::default())
                }
            }
        };
        let activity = store
            .as_ref()
            .map(|store| ActivityLog::new(store.directory()));
        let themes = store
            .as_ref()
            .map_or_else(bundled_themes, |store| load_themes(store.directory()));
        let timer = Timer::new(timer_config(&prefs));
        let callback = app.clone();
        let mut desktop = Desktop::new(headless, move |action| {
            let Some(app) = &callback else { return };
            match action {
                DesktopAction::Show(token) => {
                    let controls = app.clone();
                    app.update_if(move |state, _| {
                        if controls.is_visible() && !state.window_minimized() {
                            controls.hide();
                        } else if let Some(token) = token {
                            controls.activate(token);
                        } else {
                            controls.open();
                        }
                        false
                    });
                }
                DesktopAction::Quit => app.quit(),
            }
        });
        desktop.configure(&prefs);
        desktop.progress(
            timer.phase().as_str(),
            false,
            timer.remaining_seconds(),
            timer.total_seconds(),
        );
        let last_volume = if prefs.volume > 0 { prefs.volume } else { 100 };
        Self {
            prefs,
            store,
            activity,
            themes,
            timer,
            phase_id: 0,
            desktop,
            window: None,
            window_visible: true,
            always_on_top: None,
            app,
            shortcuts: Shortcuts::default(),
            drawer: None,
            drawer_opener: "settings",
            last_page: Page::Timer,
            range_draft: None,
            volume_popup: None,
            last_volume,
            save_error,
            last_clock: 0.0,
            visual_time: 0.0,
            visual_clock: 0.0,
            impact: 0.0,
            celebration_started: None,
            system_reduced_motion: Cell::new(false),
            headless,
            pilot_only: false,
        }
    }

    fn theme(&self) -> &Theme {
        selected_theme(&self.themes, self.prefs.theme.as_deref())
    }

    fn choose_avatar(&mut self, avatar: Avatar, tx: &mut Tx) {
        if self.prefs.avatar != avatar {
            self.prefs.avatar = avatar;
            self.interface_click();
            self.save_preferences();
            tx.announce(format!("{} selected", avatar.name()), LiveRegion::Polite);
        }
    }

    fn open_avatar_gallery(&mut self, tx: &mut Tx) {
        self.drawer_opener = ui::CHOOSE_AVATAR_KEY;
        self.select_page(Some(Page::Avatars), tx);
        tx.focus_when_shown(ui::avatar_key(self.prefs.avatar), tx.focus_visible());
    }

    fn celebration_progress(&self) -> Option<f32> {
        self.celebration_started.map(|start| {
            if self.motion_enabled() {
                ((self.last_clock - start) / CELEBRATION_SECONDS).clamp(0.0, 1.0) as f32
            } else {
                0.45
            }
        })
    }

    fn select_page(&mut self, page: Option<Page>, tx: &mut Tx) {
        if self.drawer == page {
            return;
        }
        self.shortcuts.capture = None;
        self.volume_popup = None;
        self.range_draft = None;
        self.drawer = page;
        if let Some(page) = page {
            self.last_page = page;
            tx.focus_when_shown(ui::tab_key(page), tx.focus_visible());
        } else {
            tx.focus_when_shown(
                std::mem::replace(&mut self.drawer_opener, "settings"),
                tx.focus_visible(),
            );
            self.visual_clock = tx.clock();
            self.schedule(tx);
        }
    }

    fn play_timer(&mut self, action: TimerAction, tx: &mut Tx) {
        self.advance_to(tx.clock(), tx);
        let event = match (action, self.timer.status()) {
            (TimerAction::Toggle, _) => self.timer.toggle(),
            (TimerAction::Start { phase_id }, Status::Ready | Status::Waiting)
            | (TimerAction::Resume { phase_id }, Status::Paused)
            | (TimerAction::Pause { phase_id }, Status::Running)
                if phase_id == self.phase_id =>
            {
                self.timer.toggle()
            }
            (TimerAction::Reset, _) => self.timer.reset(),
            (TimerAction::Skip, _) => self.timer.skip(),
            (TimerAction::SkipPhase { phase_id }, _) if phase_id == self.phase_id => {
                self.timer.skip()
            }
            _ => None,
        };
        if let Some(event) = event {
            let cue = match event {
                TimerEvent::Started(_) | TimerEvent::Resumed(_) => Cue::Start,
                TimerEvent::Paused(_) => Cue::Pause,
                TimerEvent::Reset(_) => Cue::Reset,
                _ => Cue::Click,
            };
            self.desktop.cue(cue, self.prefs.volume);
            self.handle_timer_event(event, tx);
        }
        self.schedule(tx);
    }

    fn advance_to(&mut self, clock: f64, tx: &mut Tx) -> bool {
        if clock <= self.last_clock {
            return false;
        }
        let elapsed = clock - self.last_clock;
        self.last_clock = clock;
        let event = self.timer.advance(Duration::from_secs_f64(elapsed));
        if let Some(event) = event {
            self.handle_timer_event(event, tx);
        }
        event.is_some()
    }

    fn handle_timer_event(&mut self, event: TimerEvent, tx: &mut Tx) {
        if !matches!(event, TimerEvent::Tick(_)) {
            self.visual_clock = tx.clock();
            self.impact = 1.0;
            match tx.focused() {
                Some("start-pause") => tx.focus_when_shown("start-pause", tx.focus_visible()),
                Some("skip") if matches!(event, TimerEvent::Completed { .. }) => {
                    tx.focus_when_shown("skip", tx.focus_visible());
                }
                _ => {}
            }
        }
        let log = match event {
            TimerEvent::Started(phase) => Some((phase, "started")),
            TimerEvent::Resumed(phase) => Some((phase, "resumed")),
            TimerEvent::Paused(phase) => Some((phase, "paused")),
            TimerEvent::Reset(phase) => Some((phase, "reset")),
            TimerEvent::Completed { phase, .. } => Some((phase, "completed")),
            TimerEvent::Tick(_) => None,
        };
        if let (Some(activity), Some((phase, action))) = (&self.activity, log) {
            let phase = match phase {
                Phase::Work => "focus round",
                Phase::ShortBreak => "short break",
                Phase::LongBreak => "long break",
            };
            if let Err(error) = activity.record(&format!("{phase} {action}")) {
                eprintln!("Could not write Pomotroid's activity log: {error}");
            }
        }
        match event {
            TimerEvent::Started(phase) | TimerEvent::Resumed(phase) => {
                self.desktop.publish(phase.as_str())
            }
            TimerEvent::Paused(_) => self.desktop.publish("paused"),
            TimerEvent::Reset(_) => self.desktop.publish("idle"),
            TimerEvent::Tick(phase) => {
                if (phase == Phase::Work && self.prefs.tick_sounds)
                    || (phase != Phase::Work && self.prefs.tick_sounds_during_break)
                {
                    self.desktop.tick(self.prefs.volume);
                }
            }
            TimerEvent::Completed { next, .. } => {
                self.phase_id += 1;
                let celebrate = event.celebrates_focus();
                self.celebration_started = celebrate.then_some(tx.clock());
                self.desktop.publish("idle");
                self.desktop.round_changed(
                    next.as_str(),
                    self.prefs.volume,
                    self.prefs.notifications,
                    celebrate,
                );
                self.configure_desktop();
                tx.announce(
                    if celebrate {
                        format!("Focus complete! {} ready", ui::phase_name(next))
                    } else {
                        format!("{} ready", ui::phase_name(next))
                    },
                    LiveRegion::Polite,
                );
            }
        }
        self.update_tray();
    }

    fn schedule(&self, tx: &mut Tx) {
        if let Some(start) = self.celebration_started {
            tx.wake_at(start + CELEBRATION_SECONDS);
        }
        if let Some(wake) = self.timer.next_wake() {
            tx.wake_after(wake);
        }
        if self.prefs.min_to_tray
            && self.tray_available()
            && self.app.as_ref().is_some_and(AppHandle::is_visible)
        {
            tx.wake_after(Duration::from_millis(250));
        }
        if self.animate_reactor() {
            tx.wake_at(self.visual_clock + FRAME_INTERVAL);
        }
    }

    fn interface_click(&self) {
        self.desktop.cue(Cue::Click, self.prefs.volume);
    }

    fn boop(&mut self, tx: &mut Tx) {
        let cue = match self.prefs.avatar {
            Avatar::Tomato => Cue::Boop,
            Avatar::Luma => Cue::Flutter,
            Avatar::Clack => Cue::Claws,
        };
        self.desktop.cue(cue, self.prefs.volume);
        self.visual_clock = tx.clock();
        self.impact = 2.0;
        self.schedule(tx);
    }

    fn motion_enabled(&self) -> bool {
        self.prefs.visual_motion && !self.system_reduced_motion.get()
    }

    fn animate_reactor(&self) -> bool {
        self.motion_enabled()
            && self.drawer.is_none()
            && (self.timer.status() != Status::Paused
                || self.impact > 0.0
                || self.celebration_started.is_some())
            && (self.headless
                || (self.window_visible
                    && self.app.as_ref().is_some_and(AppHandle::is_visible)
                    && !self.window_minimized()))
    }

    fn pulse(&self) -> f32 {
        if self.motion_enabled() {
            self.impact
        } else {
            0.0
        }
    }

    fn advance_reactor(&mut self, clock: f64) -> bool {
        if !self.animate_reactor() {
            self.visual_clock = clock;
            self.impact = 0.0;
            return false;
        }
        let elapsed = clock - self.visual_clock;
        if elapsed + 0.000_001 < FRAME_INTERVAL {
            return false;
        }
        self.visual_clock = clock;
        let speed = match self.timer.status() {
            Status::Paused => 0.0,
            Status::Running => 1.0,
            Status::Ready | Status::Waiting => 0.5,
        };
        self.visual_time += elapsed.min(0.12) as f32 * speed;
        let decay = if self.impact > 1.0 { 2.7 } else { 1.6 };
        self.impact = (self.impact - elapsed as f32 * decay).max(0.0);
        true
    }

    fn hover_volume(&mut self, over: bool, tx: &mut Tx) {
        if over {
            self.volume_popup = Some(f64::INFINITY);
        } else if self.volume_popup.is_some() {
            let delay = Duration::from_millis(450);
            self.volume_popup = Some(tx.clock() + delay.as_secs_f64());
            tx.wake_after(delay);
        }
    }

    fn apply_preferences(&mut self, change: PreferenceChange, tx: &mut Tx) {
        self.advance_to(tx.clock(), tx);
        let reset_timer = change == PreferenceChange::ResetTimerDefaults;
        if reset_timer {
            self.prefs.reset_timer_defaults();
        }
        let event = self.timer.configure(timer_config(&self.prefs));
        let event = event.or_else(|| {
            if reset_timer {
                self.timer.reset()
            } else {
                None
            }
        });
        if let Some(event) = event {
            self.handle_timer_event(event, tx);
        }
        self.configure_desktop();
        self.save_preferences();
        self.schedule(tx);
    }

    fn save_preferences(&mut self) {
        if let Some(store) = &self.store {
            self.save_error = store
                .save(&self.prefs)
                .err()
                .map(|error| format!("Could not save preferences. {error}"));
        }
    }

    fn configure_desktop(&mut self) {
        let on_break = self.timer.phase() != Phase::Work;
        self.desktop.configure(&self.prefs);
        self.update_tray();
        let top = self.prefs.always_on_top && !(on_break && self.prefs.break_always_on_top);
        if self.always_on_top != Some(top)
            && let Some(window) = &self.window
        {
            window.set_always_on_top(top);
            self.always_on_top = Some(top);
        }
    }

    fn tray_available(&self) -> bool {
        self.desktop.tray_available()
    }

    fn update_tray(&mut self) {
        self.desktop.progress(
            self.timer.phase().as_str(),
            self.timer.status() == Status::Running,
            self.timer.remaining_seconds(),
            self.timer.total_seconds(),
        );
    }

    fn hide_minimized_window(&self) {
        if self.prefs.min_to_tray
            && self.tray_available()
            && self.window_minimized()
            && let Some(app) = &self.app
            && app.is_visible()
        {
            app.hide();
        }
    }

    fn window_minimized(&self) -> bool {
        self.window
            .as_ref()
            .and_then(WindowHandle::placement)
            .is_some_and(|placement| placement.minimized)
    }
}

fn poll(state: &mut State, clock: f64, tx: &mut Tx) -> bool {
    state.hide_minimized_window();
    let mut changed = state.advance_to(clock, tx);
    if state
        .celebration_started
        .is_some_and(|start| clock >= start + CELEBRATION_SECONDS)
    {
        state.celebration_started = None;
        changed = true;
    }
    changed |= state.advance_reactor(clock);
    if state.volume_popup.is_some_and(|due| due <= clock) && state.range_draft.is_none() {
        state.volume_popup = None;
        changed = true;
    }
    if state
        .shortcuts
        .capture
        .is_some_and(|action| tx.focused() != Some(action.key()))
    {
        state.shortcuts.capture = None;
        changed = true;
    }
    state.schedule(tx);
    changed
}

fn on_close(state: &mut State, tx: &mut Tx) {
    if !(state.prefs.min_to_tray_on_close && state.tray_available()) {
        tx.quit();
    }
}

fn on_key(state: &mut State, key: &KeyEvent, tx: &mut Tx) -> bool {
    if key.key == Key::Escape && key.mods == Mods::default() {
        if state.shortcuts.capture.take().is_some() {
            return true;
        }
        if state.volume_popup.take().is_some() {
            return true;
        }
        if state.drawer.is_some() {
            state.select_page(None, tx);
            return true;
        }
    }
    if state.drawer.is_none()
        && key.mods == Mods::default()
        && matches!(&key.key, Key::Text(value) if value == " ")
    {
        if !tx.key_repeat() {
            state.play_timer(TimerAction::Toggle, tx);
        }
        return true;
    }
    if key.is_command('q') && !key.mods.shift && !key.mods.alt {
        tx.quit();
        return true;
    }
    false
}

fn view(state: &State, cx: &mut rune::Cx<State>) -> rune::El {
    let reduced = cx.system_reduced_motion();
    let was_reduced = state.system_reduced_motion.replace(reduced);
    cx.reduced_motion(reduced || !state.prefs.visual_motion);
    if was_reduced
        && !reduced
        && let Some(app) = &state.app
    {
        app.update_if(|state, tx| {
            state.schedule(tx);
            false
        });
    }
    ui::view(state, cx)
}

fn prepare_focus_finish(state: &mut State) {
    state.timer.toggle();
    state.timer.advance(Duration::from_secs(
        u64::from(state.timer.total_seconds()) - 2,
    ));
}

fn spec() -> AppSpec<State> {
    AppSpec {
        min_size: Some(SIZE),
        fonts: FONTS,
        families: ("Lato", "Roboto Mono"),
        poll: Some(poll),
        setup: Some(|_, wake| reactor::setup_images(wake)),
        on_key: Some(on_key),
        scenes: &[
            ("timer", |_| {}),
            ("timer-settings", |state| state.drawer = Some(Page::Timer)),
            ("options", |state| state.drawer = Some(Page::Options)),
            ("themes", |state| state.drawer = Some(Page::Themes)),
            ("avatars", |state| state.drawer = Some(Page::Avatars)),
            ("focus-finish", prepare_focus_finish),
            ("pilot-idle", |state| state.pilot_only = true),
            ("pilot-focus-finish", |state| {
                prepare_focus_finish(state);
                state.pilot_only = true;
            }),
            ("about", |state| state.drawer = Some(Page::About)),
            ("short-break", |state| {
                state.timer.skip();
            }),
            ("long-break", |state| {
                while state.timer.phase() != Phase::LongBreak {
                    state.timer.skip();
                }
            }),
        ],
        ..AppSpec::new("Pomotroid", SIZE, || State::new(true, None), view)
    }
}

fn main() {
    let headless = rune::is_headless();
    rune::set_app_id("com.splode.pomotroid");
    if !headless {
        #[cfg(target_os = "windows")]
        rune::set_app_icon_resource(1);
        #[cfg(not(target_os = "windows"))]
        if let Err(error) = rune::set_app_icon(include_bytes!("../static/icon.png").to_vec()) {
            eprintln!("Could not set the Pomotroid app icon: {error}");
        }
    }
    let app = App::new(spec())
        .window_options(WindowOptions {
            resizable: false,
            ..WindowOptions::default()
        })
        .titlebar(rune::Titlebar::new(TITLEBAR_HEIGHT))
        .keep_running()
        .on_focus(|state, focused, tx| {
            if !focused {
                state.shortcuts.capture = None;
            } else {
                state.schedule(tx);
            }
        })
        .on_visibility(|state, visible, tx| {
            state.window_visible = visible;
            state.visual_clock = tx.clock();
            if visible {
                state.schedule(tx);
            }
        })
        .on_close(on_close);
    let handle = app.handle();
    let opened = handle.clone();
    handle.update(|state, tx| state.initialize_shortcuts(tx));
    app.init(move || State::new(headless, Some(handle)))
        .on_window(move |window| {
            let window = window.clone();
            opened.update(move |state, tx| {
                state.window = Some(window);
                state.always_on_top = None;
                state.configure_desktop();
                state.schedule(tx);
            });
        })
        .run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    fn runtime(prepare: impl FnOnce(&mut State)) -> Runtime<State> {
        let mut state = State::new(true, None);
        prepare(&mut state);
        let mut runtime = App::new(spec())
            .init(move || state)
            .headless_runtime(SIZE, Env::new(false, 1.0));
        runtime.frame(0.0);
        runtime
    }

    fn queue_press(runtime: &mut Runtime<State>, key: &str) {
        let (x, y) = runtime.find(key).expect(key);
        runtime.pointer_down(x, y);
        runtime.pointer_up(x, y);
    }

    #[test]
    fn queued_start_does_not_pause_an_automatically_started_break() {
        let mut runtime = runtime(|state| {
            state.timer.skip();
        });
        queue_press(&mut runtime, "start-pause");
        runtime.frame(1.5);
        runtime.update(|state, _| {
            assert_eq!(state.timer.phase(), Phase::ShortBreak);
            assert_eq!(state.timer.status(), Status::Running);
        });

        queue_press(&mut runtime, "start-pause");
        runtime.frame(0.1);
        runtime.update(|state, _| assert_eq!(state.timer.status(), Status::Paused));
    }

    #[test]
    fn queued_skip_only_completes_the_displayed_phase() {
        for (elapsed, celebration) in [(1.9, false), (2.0, true)] {
            let mut runtime = runtime(prepare_focus_finish);
            queue_press(&mut runtime, "skip");
            runtime.frame(elapsed);
            runtime.update(|state, _| {
                assert_eq!(state.timer.phase(), Phase::ShortBreak);
                assert_eq!(state.timer.completed_work(), 1);
                assert_eq!(state.celebration_started.is_some(), celebration);
            });
        }
    }

    #[test]
    fn similar_theme_names_are_independently_selectable_and_muted_text_stays_visible() {
        let mut runtime = runtime(|state| {
            let mut theme = state.themes[0].clone();
            theme.name = "My Theme".into();
            theme.background = 0x000000ff;
            theme.background_light = 0x000000ff;
            theme.background_lightest = 0x000000ff;
            theme.foreground = 0xd0d0d0ff;
            theme.foreground_darker = 0xffffff00;
            let mut opaque = theme.clone();
            opaque.name = "My-Theme".into();
            opaque.foreground_darker = 0xffffffff;
            state.themes = vec![theme, opaque];
            state.drawer = Some(Page::Themes);
        });
        for (name, status_color) in [("My Theme", "#d0d0d0ff"), ("My-Theme", "#ffffffff")] {
            let key = runtime
                .elements()
                .into_iter()
                .find(|element| element.label.as_deref() == Some(name))
                .and_then(|element| element.key)
                .expect(name);
            queue_press(&mut runtime, &key);
            runtime.frame(0.1);
            runtime.update(|state, _| {
                assert_eq!(state.prefs.theme.as_deref(), Some(name));
                state.drawer = None;
            });
            runtime.frame(0.1);
            let ready = runtime
                .elements()
                .into_iter()
                .find(|element| element.text.as_deref() == Some("Ready"))
                .expect("timer status");
            assert_eq!(
                ready.text_color.map(|color| color.hex()).as_deref(),
                Some(status_color)
            );
            runtime.update(|state, _| state.drawer = Some(Page::Themes));
            runtime.frame(0.1);
        }
    }
}
