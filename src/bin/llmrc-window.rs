//! The llmrc window on Windows, and its icon next to the clock. It only shows
//! things: `llmrc window --app`, which it starts, does the work. See src/app.rs
//! for how the two talk.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
#[path = "../popup.rs"]
mod popup;

#[cfg(not(windows))]
fn main() {
    eprintln!("This is only for Windows. Here, run: llmrc window");
    std::process::exit(1);
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    match show::main() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            popup::complain(&format!(
                "llmrc cannot start: {e:#}. Try installing it again."
            ));
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
mod show {
    use std::{
        io::{BufRead, BufReader, Write},
        os::windows::process::CommandExt,
        path::PathBuf,
        process::{ChildStdin, Command, Stdio},
        time::{Duration, Instant},
    };

    use anyhow::{Context, Result, bail};
    use tao::{
        dpi::LogicalSize,
        event::{Event, StartCause, WindowEvent},
        event_loop::{
            ControlFlow, EventLoop, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget,
        },
        window::{Fullscreen, Icon, Window, WindowBuilder, WindowId},
    };
    use tray_icon::{
        MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
        menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    };
    use windows_sys::Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0},
        System::Threading::{
            CREATE_NO_WINDOW, CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects,
        },
        UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow},
    };
    use wry::{NewWindowResponse, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows};

    enum News {
        /// A line from llmrc.
        Line(String),
        /// It has ended, and said why itself if something was wrong.
        Ended,
        /// llmrc was opened once more: the number of an event in `EVENTS`.
        Again(usize),
        Menu(String),
        IconClicked,
        /// The button on a page.
        FullScreen(WindowId),
    }

    /// By these a second one of this program tells the first what is wanted, and
    /// the words with which that is passed on.
    const EVENTS: [(&str, &str); 2] = [
        ("Local\\llmrc-window-show", "show"),
        ("Local\\llmrc-window-share", "share"),
    ];

    pub fn main() -> Result<()> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        match &args.iter().map(|a| &**a).collect::<Vec<_>>()[..] {
            [] => app(0),
            ["--tray"] => app(1),
            ["--screen", url, name, folder] => screen(url, name, folder.into()),
            _ => bail!("it was started in a way it does not know"),
        }
    }

    /// Only one runs for each person who is logged in. The first to make the last
    /// event is the one, and by then it has the others too. Returns nothing if there
    /// is one already, which then does what was `wanted`.
    fn only_one(wanted: usize) -> Result<Option<[usize; 2]>> {
        let mut all = [0; 2];
        let mut first = false;
        for (at, (name, _)) in EVENTS.iter().enumerate() {
            let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
            // SAFETY: the name ends in a zero. The handle is never closed, as
            // others find us by it for as long as we run.
            let (event, error) = unsafe {
                let e = CreateEventW(std::ptr::null(), 0, 0, name.as_ptr());
                (e, GetLastError())
            };
            if event.is_null() {
                return Err(std::io::Error::from_raw_os_error(error as i32).into());
            }
            first = error != ERROR_ALREADY_EXISTS;
            all[at] = event as usize;
        }
        if first {
            return Ok(Some(all));
        }
        // SAFETY: takes a number and a handle made above. The first lets the
        // other one come to the front, which Windows allows only to us.
        unsafe {
            AllowSetForegroundWindow(ASFW_ANY);
            if SetEvent(all[wanted] as HANDLE) == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        Ok(None)
    }

    fn listen(events: [usize; 2], to: EventLoopProxy<News>) {
        std::thread::spawn(move || {
            let events = events.map(|e| e as HANDLE);
            loop {
                // SAFETY: both handles stay open for as long as we run.
                let which = unsafe { WaitForMultipleObjects(2, events.as_ptr(), 0, INFINITE) };
                let at = which.wrapping_sub(WAIT_OBJECT_0) as usize;
                if at >= EVENTS.len() || to.send_event(News::Again(at)).is_err() {
                    return;
                }
            }
        });
    }

    /// Starts llmrc itself. What it says comes as `News`.
    fn start_llmrc(to: EventLoopProxy<News>) -> Result<ChildStdin> {
        let program = std::env::current_exe()?.with_file_name("llmrc.exe");
        let mut child = Command::new(program)
            .args(["window", "--app", &std::process::id().to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .context("llmrc.exe does not start")?;
        let words = child.stdin.take().context("no way to talk to llmrc")?;
        let out = child.stdout.take().context("no way to hear llmrc")?;
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if to.send_event(News::Line(line)).is_err() {
                    return;
                }
            }
            let _ = to.send_event(News::Ended);
        });
        Ok(words)
    }

    fn new_loop() -> EventLoop<News> {
        EventLoopBuilder::<News>::with_user_event().build()
    }

    /// The picture for this size from our icon file, as pixels.
    fn picture(size: u8) -> Result<(Vec<u8>, u32, u32)> {
        let ico = include_bytes!("../../assets/llmrc.ico");
        let count = usize::from(ico[4]);
        for entry in ico[6..].as_chunks::<16>().0.iter().take(count) {
            if entry[0] != size {
                continue;
            }
            let number = |at: usize| -> Result<usize> {
                Ok(u32::from_le_bytes(entry[at..at + 4].try_into()?) as usize)
            };
            let (length, from) = (number(8)?, number(12)?);
            let png = ico.get(from..from + length).context("a broken icon")?;
            let p = image::load_from_memory_with_format(png, image::ImageFormat::Png)?.into_rgba8();
            let (w, h) = p.dimensions();
            return Ok((p.into_raw(), w, h));
        }
        bail!("there is no icon of {size} pixels")
    }

    /// Without colour while nobody can reach this computer.
    fn tray_picture(shared: bool) -> Result<tray_icon::Icon> {
        let (mut p, w, h) = picture(32)?;
        if !shared {
            for c in p.as_chunks_mut::<4>().0 {
                let grey =
                    ((u32::from(c[0]) * 3 + u32::from(c[1]) * 6 + u32::from(c[2])) / 10) as u8;
                c[..3].fill(grey);
            }
        }
        Ok(tray_icon::Icon::from_rgba(p, w, h)?)
    }

    /// A window with a page in it. The page goes first when this is dropped.
    struct Page {
        _view: WebView,
        window: Window,
    }

    impl Page {
        fn open(
            on: &EventLoopWindowTarget<News>,
            to: &EventLoopProxy<News>,
            kept: &mut WebContext,
            url: &str,
            title: &str,
            size: (f64, f64),
        ) -> Result<Self> {
            let (p, w, h) = picture(48)?;
            let window = WindowBuilder::new()
                .with_title(title)
                .with_window_icon(Some(Icon::from_rgba(p, w, h)?))
                .with_inner_size(LogicalSize::new(size.0, size.1))
                .build(on)?;
            // Only our own page, whatever it may try to open.
            let home = url.split('#').next().unwrap_or(url).to_string();
            let (to, id) = (to.clone(), window.id());
            let view = WebViewBuilder::new_with_web_context(kept)
                .with_url(url)
                .with_clipboard(true)
                .with_devtools(false)
                // Keys such as Ctrl+P and F5 are for the other computer.
                .with_browser_accelerator_keys(false)
                .with_navigation_handler(move |to| to.starts_with(&home))
                .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
                .with_ipc_handler(move |said| {
                    if said.body() == "full screen" {
                        let _ = to.send_event(News::FullScreen(id));
                    }
                })
                .build(&window)?;
            window.set_focus();
            Ok(Self {
                _view: view,
                window,
            })
        }

        fn full_screen(&self) {
            let now = self.window.fullscreen().is_some();
            self.window
                .set_fullscreen((!now).then_some(Fullscreen::Borderless(None)));
        }

        fn to_front(&self) {
            self.window.set_minimized(false);
            self.window.set_focus();
        }
    }

    /// Older versions of Windows may lack the part that shows pages.
    fn in_browser(url: &str) {
        let started = Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn();
        if let Err(e) = started {
            super::popup::complain(&format!("No window and no browser could be opened: {e}"));
        }
    }

    const SCREEN: (f64, f64) = (1280., 800.);

    /// Only the desktop of another computer, for `llmrc view`.
    fn screen(url: &str, name: &str, folder: PathBuf) -> Result<()> {
        let on = new_loop();
        let to = on.create_proxy();
        let mut kept = WebContext::new(Some(folder));
        let title = format!("{name} - llmrc");
        let Ok(page) = Page::open(&on, &to, &mut kept, url, &title, SCREEN) else {
            in_browser(url);
            return Ok(());
        };
        let mut page = Some(page);
        on.run(move |event, _, flow| {
            let _ = &kept;
            *flow = ControlFlow::Wait;
            match event {
                Event::UserEvent(News::FullScreen(_)) => {
                    if let Some(p) = &page {
                        p.full_screen();
                    }
                }
                Event::WindowEvent {
                    event: WindowEvent::CloseRequested | WindowEvent::Destroyed,
                    ..
                } => {
                    page = None;
                    *flow = ControlFlow::Exit;
                }
                _ => {}
            }
        })
    }

    struct Tray {
        icon: TrayIcon,
        stop: MenuItem,
        shared: bool,
        /// Windows took all of it. At login the bar with the clock may not be
        /// there yet.
        done: bool,
        tried: Instant,
    }

    impl Tray {
        fn new() -> Result<Self> {
            let menu = Menu::new();
            let stop = MenuItem::with_id("stop", "Stop sharing this computer", false, None);
            menu.append_items(&[
                &MenuItem::with_id("show", "Open llmrc", true, None),
                &stop,
                &PredefinedMenuItem::separator(),
                &MenuItem::with_id("quit", "Quit", true, None),
            ])?;
            let icon = TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                .with_menu_on_left_click(false)
                .with_icon(tray_picture(false)?)
                .build()?;
            let mut me = Self {
                icon,
                stop,
                shared: false,
                done: false,
                tried: Instant::now(),
            };
            me.draw();
            Ok(me)
        }

        fn show(&mut self, shared: bool) {
            self.shared = shared;
            self.stop.set_enabled(shared);
            self.draw();
        }

        fn draw(&mut self) {
            let text = if self.shared {
                "llmrc: this computer is shared"
            } else {
                "llmrc: this computer is not shared"
            };
            self.tried = Instant::now();
            self.done = tray_picture(self.shared)
                .is_ok_and(|p| self.icon.set_icon(Some(p)).is_ok())
                && self.icon.set_tooltip(Some(text)).is_ok();
        }
    }

    fn say(llmrc: &mut Option<ChildStdin>, word: &str) {
        if let Some(l) = llmrc {
            // If it has ended, we hear of that too.
            let _ = writeln!(l, "{word}");
        }
    }

    fn app(wanted: usize) -> Result<()> {
        let Some(events) = only_one(wanted)? else {
            return Ok(());
        };
        let on = new_loop();
        let to = on.create_proxy();
        listen(events, to.clone());
        let p = to.clone();
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
            let _ = p.send_event(News::Menu(e.id.0));
        })));
        let p = to.clone();
        TrayIconEvent::set_event_handler(Some(move |e| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = e
            {
                let _ = p.send_event(News::IconClicked);
            }
        }));
        // llmrc ends when this is closed.
        let mut llmrc = Some(start_llmrc(to.clone())?);
        let mut tray: Option<Tray> = None;
        let mut kept: Option<WebContext> = None;
        // The window of llmrc itself, and the desktops of others.
        let mut main: Option<Page> = None;
        let mut screens: Vec<Page> = vec![];
        on.run(move |event, on, flow| {
            match event {
                // Nobody is shared before there is an icon to see it by.
                Event::NewEvents(StartCause::Init) => match Tray::new() {
                    Ok(t) => {
                        tray = Some(t);
                        say(&mut llmrc, EVENTS[wanted].1);
                    }
                    Err(e) => {
                        llmrc = None;
                        super::popup::complain(&format!(
                            "llmrc cannot show its icon next to the clock, so it ends: {e:#}"
                        ));
                        *flow = ControlFlow::Exit;
                        return;
                    }
                },
                Event::UserEvent(News::Line(line)) => {
                    let (word, rest) = line.split_once(' ').unwrap_or((&line, ""));
                    match (word, rest) {
                        ("folder", dir) => kept = Some(WebContext::new(Some(dir.into()))),
                        ("open", url) => match (&main, &mut kept) {
                            (Some(p), _) => p.to_front(),
                            (None, Some(k)) => {
                                match Page::open(on, &to, k, url, "llmrc", (520., 760.)) {
                                    Ok(p) => main = Some(p),
                                    Err(_) => in_browser(url),
                                }
                            }
                            _ => {}
                        },
                        ("screen", rest) => {
                            if let (Some((url, name)), Some(k)) = (rest.split_once(' '), &mut kept)
                            {
                                let title = format!("{name} - llmrc");
                                match Page::open(on, &to, k, url, &title, SCREEN) {
                                    Ok(p) => screens.push(p),
                                    Err(_) => in_browser(url),
                                }
                            }
                        }
                        ("shared", _) | ("not", "shared") => {
                            if let Some(t) = &mut tray {
                                t.show(word == "shared");
                            }
                        }
                        ("quit", _) => {
                            *flow = ControlFlow::Exit;
                            return;
                        }
                        _ => {}
                    }
                }
                Event::UserEvent(News::Ended) => {
                    *flow = ControlFlow::Exit;
                    return;
                }
                Event::UserEvent(News::Again(at)) => say(&mut llmrc, EVENTS[at].1),
                Event::UserEvent(News::IconClicked) => say(&mut llmrc, "show"),
                Event::UserEvent(News::Menu(id)) => {
                    if id == "quit" {
                        *flow = ControlFlow::Exit;
                        return;
                    }
                    say(&mut llmrc, &id);
                }
                Event::UserEvent(News::FullScreen(id)) => {
                    if let Some(p) = screens.iter().find(|p| p.window.id() == id) {
                        p.full_screen();
                    }
                }
                // The icon stays, and so does everything that llmrc does.
                Event::WindowEvent {
                    window_id,
                    event: WindowEvent::CloseRequested | WindowEvent::Destroyed,
                    ..
                } => {
                    main = main.take().filter(|p| p.window.id() != window_id);
                    screens.retain(|p| p.window.id() != window_id);
                }
                _ => {}
            }
            let again = Duration::from_secs(2);
            *flow = match &mut tray {
                Some(t) if !t.done => {
                    if t.tried.elapsed() >= again {
                        t.draw();
                    }
                    ControlFlow::WaitUntil(t.tried + again)
                }
                _ => ControlFlow::Wait,
            };
        })
    }
}
