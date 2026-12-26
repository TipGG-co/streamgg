//! The browser source in the native engine (ADR 0010): an animated page from a local server at an
//! address shaped like a TipGG widget's (`http://localhost:<port>/alert?token=x`), over a colour
//! backdrop, recorded and read back. No network: the server is in this process, on loopback.
//!
//! It checks that the page's pictures reach the programme at 25 or more a second (the source's
//! default is 30), the right way up and with a transparent background; that a page from a file
//! shows too; that a page whose source has `shutdown` off is kept while nothing shows it and one
//! with `shutdown` on is closed; that the web engine's processes end with the last page, and that
//! the page comes back when something hides or minimises WebView2's windows (Windows);
//! and it reports what one browser source costs, the engine's process and the web engine's
//! processes (WebKit's on macOS, WebView2's on Windows) apart. Not a libtest case
//! (`harness = false` in `Cargo.toml`): the backend starts on the main thread, whose run loop the
//! test runs on macOS, as the shell does; on Windows the pages have a thread of their own.
//!
//! - `STREAMGG_NATIVE_SECONDS`: how long each measured recording is (default 4).
//! - `STREAMGG_NATIVE_KEEP`: a folder to copy the recording with the page to.

mod common;

#[cfg(not(any(windows, target_os = "macos")))]
fn main() {
    println!("native_browser: browser sources are drawn on Windows and macOS only (ADR 0010)");
}

#[cfg(any(windows, target_os = "macos"))]
fn main() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use common::{TempDir, process_usage, pump_for, pump_until};
    use serde_json::json;
    use streamgg_engine::{
        CanvasKind, Engine, MediaConfig, NewSource, OutputConfig, OutputState, SourceKind,
    };
    use streamgg_ffmpeg::{Decoded, Demuxer};

    /// A box that moves 400 pixels a second under a red bar, on a transparent page.
    const PAGE: &str = "<!doctype html><html><head><style>\
        html,body{margin:0;background:transparent;overflow:hidden}\
        #bar{position:absolute;left:0;top:0;width:100%;height:40px;background:#f00}\
        #box{position:absolute;left:0;top:200px;width:100px;height:100px;background:#0f0}\
        </style></head><body><div id=bar></div><div id=box></div><script>\
        function step(t){document.getElementById('box').style.transform=\
        'translateX('+(t*0.4%1700)+'px)';requestAnimationFrame(step)}\
        requestAnimationFrame(step)</script></body></html>";
    /// The backdrop: blue 0x40, green 0x20, red 0x10 (the format's colours are ABGR).
    const BACKDROP: u32 = 0xFF40_2010;

    /// Runs the main thread's run loop, where the pages live, and pumps the engine, for `time`.
    #[cfg(target_os = "macos")]
    fn run(engine: &mut Engine, time: Duration) {
        use objc2_foundation::{NSDate, NSRunLoop};
        let end = Instant::now() + time;
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            engine.pump_media();
            let started = Instant::now();
            let slice = left.min(Duration::from_millis(20)).as_secs_f64();
            NSRunLoop::currentRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(slice));
            // A run loop with nothing in it returns at once.
            if started.elapsed() < Duration::from_millis(1) {
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    /// Pumps the engine for `time`: the pages live on a thread of their own.
    #[cfg(windows)]
    fn run(engine: &mut Engine, time: Duration) {
        pump_for(engine, time);
    }

    /// A process of the web engine: pid, resident kilobytes, CPU seconds and name.
    type WebProcess = (u32, u64, f64, String);

    /// WebKit's processes on this machine.
    #[cfg(target_os = "macos")]
    fn web_processes() -> Vec<WebProcess> {
        let ps = std::process::Command::new("ps")
            .args(["-A", "-o", "pid=,rss=,cputime=,comm="])
            .output()
            .expect("ps runs");
        let text = String::from_utf8_lossy(&ps.stdout).into_owned();
        let seconds = |clock: &str| {
            let clock = clock.replace('-', ":");
            clock.split(':').fold(0.0, |total, part| {
                total * 60.0 + part.parse::<f64>().unwrap_or(0.0)
            })
        };
        text.lines()
            .filter(|line| line.contains("com.apple.WebKit"))
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let pid = fields.next()?.parse().ok()?;
                let rss = fields.next()?.parse().ok()?;
                let cpu = seconds(fields.next()?);
                let name = fields.collect::<Vec<_>>().join(" ");
                Some((pid, rss, cpu, name))
            })
            .collect()
    }

    /// The WebView2 processes this process started, and theirs.
    #[cfg(windows)]
    fn web_processes() -> Vec<WebProcess> {
        // The name, and for Chromium's child processes their role: `--type` and the utility's.
        let query = "Get-CimInstance Win32_Process | ForEach-Object { \
                     $role = ''; if ($_.CommandLine -match '--type=(\\S+)') { $role = $Matches[1] }; \
                     if ($_.CommandLine -match '--utility-sub-type=(\\S+)') { $role = $Matches[1] }; \
                     '{0} {1} {2} {3} {4} {5}' -f $_.ProcessId, $_.ParentProcessId, \
                     $_.WorkingSetSize, ($_.KernelModeTime + $_.UserModeTime), $_.Name, $role }";
        let listed = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", query])
            .output()
            .expect("PowerShell runs");
        let text = String::from_utf8_lossy(&listed.stdout).into_owned();
        // pid, parent, bytes, CPU time in 100 ns, name
        let all: Vec<(u32, u32, u64, u64, String)> = text
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let mut number = || fields.next()?.parse::<u64>().ok();
                let (pid, parent) = (number()? as u32, number()? as u32);
                let (bytes, ticks) = (number()?, number()?);
                Some((
                    pid,
                    parent,
                    bytes,
                    ticks,
                    fields.collect::<Vec<_>>().join(" "),
                ))
            })
            .collect();
        let mut ours = vec![std::process::id()];
        // Descendants, whatever order the system lists them in.
        while let Some(more) = all
            .iter()
            .find(|(pid, parent, ..)| ours.contains(parent) && !ours.contains(pid))
        {
            ours.push(more.0);
        }
        all.into_iter()
            .filter(|(pid, .., name)| ours.contains(pid) && name.starts_with("msedgewebview2.exe"))
            .map(|(pid, _, bytes, ticks, name)| (pid, bytes / 1024, ticks as f64 / 1e7, name))
            .collect()
    }

    /// Where the box is in a picture: its left edge in the row through its middle. Also whether
    /// the bar is red at the top, and what is left of the box below the bar (the backdrop).
    struct Picture {
        box_left: Option<usize>,
        bar_red: bool,
        backdrop: [u8; 3],
    }

    fn pictures(path: &Path) -> Vec<Picture> {
        let mut demuxer = Demuxer::open(
            path.to_str().unwrap(),
            false,
            Arc::new(AtomicBool::new(false)),
        )
        .expect("the recording opens");
        let mut found = Vec::new();
        while let Some(decoded) = demuxer.decode_next().expect("the recording decodes") {
            let Decoded::Video(frame) = decoded else {
                continue;
            };
            let bgra = frame.bgra().unwrap();
            let pixel = |x: usize, y: usize| {
                let at = y * bgra.stride + x * 4;
                [bgra.data[at], bgra.data[at + 1], bgra.data[at + 2]]
            };
            let green = |[b, g, r]: [u8; 3]| g > 180 && r < 80 && b < 80;
            let box_left = (0..bgra.width as usize).find(|&x| green(pixel(x, 250)));
            let [b, g, r] = pixel(bgra.width as usize - 4, 20);
            found.push(Picture {
                box_left,
                bar_red: r > 180 && g < 80 && b < 80,
                backdrop: pixel(bgra.width as usize - 4, 600),
            });
        }
        found
    }

    let seconds = std::env::var("STREAMGG_NATIVE_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(4_u64);
    let dir =
        TempDir(std::env::temp_dir().join(format!("streamgg-browser-{}", std::process::id())));
    let recordings = dir.0.join("recordings");
    std::fs::create_dir_all(&dir.0).unwrap();
    let file = dir.0.join("page.html");
    std::fs::write(&file, PAGE).unwrap();

    // The local server: the page for every request, and the request lines it saw.
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port on loopback");
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&requests);
    let serve = move |mut stream: std::net::TcpStream, seen: Arc<Mutex<Vec<String>>>| {
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        while !request.windows(4).any(|end| end == b"\r\n\r\n") {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return,
                Ok(read) => request.extend_from_slice(&buffer[..read]),
            }
        }
        let line = String::from_utf8_lossy(&request)
            .lines()
            .next()
            .unwrap_or("")
            .to_owned();
        seen.lock().unwrap().push(line);
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n",
            PAGE.len()
        );
        let _ = stream.write_all(header.as_bytes());
        let _ = stream.write_all(PAGE.as_bytes());
    };
    // A thread per connection: a browser may open one it sends nothing on, for later.
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let seen = Arc::clone(&seen);
            thread::spawn(move || serve(stream, seen));
        }
    });
    let address = format!("http://localhost:{port}/alert?token=x");
    let pages = || {
        let requests = requests.lock().unwrap();
        requests
            .iter()
            .filter(|line| line.starts_with("GET /alert?token=x "))
            .count()
    };

    let mut engine = Engine::open(dir.0.join("collections"), |_| {}).expect("the engine opens");
    engine
        .start_media(MediaConfig {
            fps: 60,
            recording_dir: recordings.clone(),
            browser_data_dir: dir.0.join("browser"),
            channels: Default::default(),
        })
        .expect("the native engine starts");
    engine.configure_outputs(OutputConfig::in_folder(recordings.clone()));
    let scene = engine.program_scene();
    let backdrop = json!({ "color": BACKDROP, "width": 1920, "height": 1080 });
    let new = NewSource {
        kind: SourceKind::Color,
        name: "Backdrop".into(),
        settings: backdrop.as_object().cloned().unwrap(),
        tipgg_widget: None,
    };
    engine.create_source(Some(scene), new).unwrap();

    // Records for `time` while the run loop runs; returns the file and what the engine's process
    // and the web engine's processes in `web` used: CPU percent of one core and resident
    // megabytes. Listing the web processes can take a second (PowerShell), so their CPU is over
    // the time between the two lists.
    let record = |engine: &mut Engine, time: Duration, web: &[u32]| {
        let web_before = web_processes();
        let web_started = Instant::now();
        let before = process_usage().expect("ps reads this process");
        let started = Instant::now();
        engine.start_recording().expect("the recording starts");
        run(engine, time);
        let elapsed = started.elapsed().as_secs_f64();
        let after = process_usage().unwrap();
        let web_after = web_processes();
        let web_elapsed = web_started.elapsed().as_secs_f64();
        engine.stop_recording().unwrap();
        let idle = |engine: &Engine| engine.snapshot().outputs.recording == OutputState::Idle;
        assert!(
            pump_until(engine, Duration::from_secs(10), idle),
            "the recording ends"
        );
        let ours = |list: &[WebProcess]| -> (u64, f64) {
            let ours = list.iter().filter(|(pid, ..)| web.contains(pid));
            ours.fold((0, 0.0), |(rss, cpu), (_, r, c, _)| (rss + r, cpu + c))
        };
        let (_, web_cpu_before) = ours(&web_before);
        let (web_rss, web_cpu_after) = ours(&web_after);
        let mut files: Vec<PathBuf> = std::fs::read_dir(&recordings)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        files.sort();
        let file = files.pop().expect("a recording");
        let usage = (
            (after.0 - before.0) / elapsed * 100.0,
            after.1,
            (web_cpu_after - web_cpu_before) / web_elapsed * 100.0,
            web_rss / 1024,
        );
        (file, usage)
    };

    // No browser source: nothing of the web engine runs, and the main thread is not needed.
    let web_before = web_processes();
    pump_for(&mut engine, Duration::from_millis(300));
    let (_, none) = record(&mut engine, Duration::from_secs(seconds), &[]);
    println!(
        "native-bench browser_sources=0 cpu_percent_of_one_core={:.1} resident_mb={}",
        none.0, none.1
    );

    // One, at a TipGG-shaped address, given at run time as `set_browser_url` does for a widget.
    // Its settings point at the file, which is what it falls back to.
    #[cfg(target_os = "macos")]
    let file_url = format!("file://{}", file.display());
    #[cfg(windows)]
    let file_url = format!("file:///{}", file.display().to_string().replace('\\', "/"));
    let settings = json!({ "url": file_url, "width": 1920, "height": 1080 });
    let new = NewSource {
        kind: SourceKind::Browser,
        name: "Alert".into(),
        settings: settings.as_object().cloned().unwrap(),
        tipgg_widget: None,
    };
    let started = Instant::now();
    let browser = engine.create_source(Some(scene), new).unwrap();
    engine
        .set_browser_url(browser, Some(address.clone()))
        .unwrap();
    assert!(
        engine.snapshot().unavailable_sources.is_empty(),
        "a browser source is drawn here"
    );
    // Nothing draws until something consumes frames, so a recording runs while the page loads.
    engine.start_recording().unwrap();
    let loaded = Instant::now() + Duration::from_secs(10);
    while pages() == 0 && Instant::now() < loaded {
        run(&mut engine, Duration::from_millis(20));
    }
    assert_eq!(
        pages(),
        1,
        "the page was asked for at its address: {requests:?}"
    );
    println!(
        "native_browser: the page was asked for {} ms after the source was made",
        started.elapsed().as_millis()
    );
    run(&mut engine, Duration::from_secs(1));
    engine.stop_recording().unwrap();
    let idle = |engine: &Engine| engine.snapshot().outputs.recording == OutputState::Idle;
    assert!(pump_until(&mut engine, Duration::from_secs(10), idle));
    let started: Vec<WebProcess> = web_processes()
        .into_iter()
        .filter(|(pid, ..)| !web_before.iter().any(|(old, ..)| old == pid))
        .collect();
    let ours: Vec<u32> = started.iter().map(|(pid, ..)| *pid).collect();
    let names: Vec<String> = started
        .iter()
        .map(|(pid, kb, _, name)| format!("{pid} {kb} {name}"))
        .collect();
    println!(
        "native_browser: web engine processes started for the page (pid, KB, name):\n{}",
        names.join("\n")
    );

    let (path, one) = record(&mut engine, Duration::from_secs(seconds), &ours);
    println!(
        "native-bench browser_sources=1 cpu_percent_of_one_core={:.1} resident_mb={} \
         web_cpu_percent_of_one_core={:.1} web_resident_mb={} (over {} processes)",
        one.0,
        one.1,
        one.2,
        one.3,
        ours.len()
    );
    if let Some(keep) = std::env::var_os("STREAMGG_NATIVE_KEEP") {
        std::fs::create_dir_all(&keep).unwrap();
        let kept = Path::new(&keep).join(path.file_name().unwrap());
        std::fs::copy(&path, &kept).unwrap();
        println!("native_browser: kept {}", kept.display());
    }

    let found = pictures(&path);
    let total = found.len();
    assert!(
        total as u64 >= seconds * 60 * 9 / 10,
        "{total} pictures in the recording"
    );
    let with_box = found
        .iter()
        .filter(|picture| picture.box_left.is_some())
        .count();
    let upright = found.iter().filter(|picture| picture.bar_red).count();
    // A new picture of the page is one where the box moved.
    let moves = found
        .windows(2)
        .filter(|pair| pair[0].box_left.is_some() && pair[0].box_left != pair[1].box_left)
        .count();
    let page_fps = moves as f64 / (total as f64 / 60.0);
    let [b, g, r] = found[total / 2].backdrop;
    println!(
        "native_browser: {total} pictures, the box in {with_box}, the bar at the top in {upright}, \
         {page_fps:.1} pictures of the page a second, backdrop below the page bgr {:?}",
        [b, g, r]
    );
    assert!(
        with_box * 10 >= total * 9,
        "the page is missing from the programme"
    );
    assert!(
        upright * 10 >= total * 9,
        "the page is upside down or missing"
    );
    assert!(
        page_fps >= 25.0,
        "{page_fps:.1} pictures of the page a second"
    );
    // The page's background is transparent: the backdrop shows through, not white or black.
    let near = |value: u8, expected: u8| value.abs_diff(expected) <= 12;
    assert!(
        near(b, 0x40) && near(g, 0x20) && near(r, 0x10),
        "the backdrop does not show through the page: bgr {:?}",
        [b, g, r]
    );

    // Something outside the app hides, then minimises, every window of this process and of
    // WebView2's (a screen automation tool did): within a few seconds the page reaches the
    // programme again.
    #[cfg(windows)]
    for (command, done) in [(0, "hidden"), (6, "minimised")] {
        let mut pids: Vec<String> = ours.iter().map(u32::to_string).collect();
        pids.push(std::process::id().to_string());
        // `ShowWindow` with `command` on every top-level window of `pids` and their children.
        let script = format!(
            "Add-Type -TypeDefinition @'\n\
             using System; using System.Runtime.InteropServices;\n\
             public static class W {{\n\
               public delegate bool P(IntPtr h, IntPtr l);\n\
               [DllImport(\"user32\")] static extern bool EnumWindows(P p, IntPtr l);\n\
               [DllImport(\"user32\")] static extern bool EnumChildWindows(IntPtr w, P p, IntPtr l);\n\
               [DllImport(\"user32\")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);\n\
               [DllImport(\"user32\")] static extern bool ShowWindow(IntPtr h, int c);\n\
               public static void All(uint[] pids, int cmd) {{\n\
                 EnumWindows((h, l) => {{\n\
                   uint p; GetWindowThreadProcessId(h, out p);\n\
                   if (Array.IndexOf(pids, p) < 0) return true;\n\
                   EnumChildWindows(h, (c, m) => {{ ShowWindow(c, cmd); return true; }}, IntPtr.Zero);\n\
                   ShowWindow(h, cmd); return true; }}, IntPtr.Zero);\n\
               }}\n\
             }}\n\
             '@\n\
             [W]::All(@({}), {command})",
            pids.join(",")
        );
        let shown = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .output()
            .expect("PowerShell runs");
        assert!(shown.status.success(), "{shown:?}");
        // The engine looks every 5 s. Nothing draws unless something consumes frames: a
        // recording runs meanwhile.
        engine.start_recording().unwrap();
        run(&mut engine, Duration::from_secs(7));
        engine.stop_recording().unwrap();
        let idle = |engine: &Engine| engine.snapshot().outputs.recording == OutputState::Idle;
        assert!(pump_until(&mut engine, Duration::from_secs(10), idle));
        let (path, usage) = record(&mut engine, Duration::from_secs(seconds), &ours);
        let found = pictures(&path);
        let with_box = found.iter().filter(|picture| picture.box_left.is_some());
        let with_box = with_box.count();
        let moves = found
            .windows(2)
            .filter(|pair| pair[0].box_left.is_some() && pair[0].box_left != pair[1].box_left)
            .count();
        let page_fps = moves as f64 / (found.len() as f64 / 60.0);
        println!(
            "native-bench browser_sources=1_windows_{done} page_fps={page_fps:.1} \
             web_cpu_percent_of_one_core={:.1} (the page in {with_box} of {} pictures)",
            usage.2,
            found.len()
        );
        assert!(
            page_fps >= 25.0,
            "with its windows {done}, {page_fps:.1} pictures of the page a second"
        );
    }

    // A preview keeps the render thread drawing for the rest.
    let view = streamgg_engine::NativeView::offscreen((640, 360)).expect("an off-screen view");
    let preview = streamgg_engine::PreviewKind::Program;
    engine.attach_preview(preview, view, (640, 360)).unwrap();
    let item = engine
        .scenes()
        .iter()
        .find(|s| s.id == scene)
        .unwrap()
        .items[0]
        .id;
    let toggle = |engine: &mut Engine| {
        engine
            .set_item_visible(scene, item, CanvasKind::Horizontal, false)
            .unwrap();
        run(engine, Duration::from_millis(500));
        engine
            .set_item_visible(scene, item, CanvasKind::Horizontal, true)
            .unwrap();
        run(engine, Duration::from_millis(1500));
    };
    run(&mut engine, Duration::from_millis(500));

    // `shutdown` off (the default): hidden and shown again, the page is the same one.
    let asked = pages();
    toggle(&mut engine);
    // Kept, the page is hidden and the web engine throttles it: what its processes use then.
    engine
        .set_item_visible(scene, item, CanvasKind::Horizontal, false)
        .unwrap();
    run(&mut engine, Duration::from_millis(500));
    let (hidden_before, started) = (web_processes(), Instant::now());
    run(&mut engine, Duration::from_secs(2));
    let hidden_after = web_processes();
    let cpu = |list: &[WebProcess]| -> f64 {
        let ours = list.iter().filter(|(pid, ..)| ours.contains(pid));
        ours.map(|(_, _, cpu, _)| cpu).sum()
    };
    let hidden = (cpu(&hidden_after) - cpu(&hidden_before)) / started.elapsed().as_secs_f64();
    println!(
        "native-bench browser_sources=1_kept_hidden web_cpu_percent_of_one_core={:.1}",
        hidden * 100.0
    );
    engine
        .set_item_visible(scene, item, CanvasKind::Horizontal, true)
        .unwrap();
    run(&mut engine, Duration::from_millis(1500));
    assert_eq!(pages(), asked, "a kept page was opened again");
    // `shutdown` on: another setting is another page, and hiding it closes it.
    engine
        .update_source_settings(
            browser,
            json!({ "shutdown": true }).as_object().cloned().unwrap(),
        )
        .unwrap();
    // A hosted machine may take seconds to open a page.
    let opened = |engine: &mut Engine, count| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while pages() < count && Instant::now() < deadline {
            run(engine, Duration::from_millis(100));
        }
        pages()
    };
    let count = opened(&mut engine, asked + 1);
    assert_eq!(count, asked + 1, "new settings open a new page");
    toggle(&mut engine);
    let count = opened(&mut engine, asked + 2);
    assert_eq!(count, asked + 2, "a page with shutdown on was kept");
    println!("native_browser: shutdown off keeps the page while hidden, shutdown on closes it");

    // Without a run-time address the page comes from the file in the settings.
    // The preview keeps that page open between recordings: a slow machine may need longer than the
    // first one to show it.
    engine.set_browser_url(browser, None).unwrap();
    let shown = (0..5).any(|_| {
        let (path, _) = record(&mut engine, Duration::from_secs(2), &[]);
        let found = pictures(&path);
        let with_box = found
            .iter()
            .filter(|picture| picture.box_left.is_some())
            .count();
        println!(
            "native_browser: from the file, the box in {with_box} of {} pictures",
            found.len()
        );
        !found.is_empty() && with_box * 2 >= found.len()
    });
    engine.detach_preview(preview);
    assert!(shown, "the page from the file is missing");

    // An address nothing answers at, as a widget's when its dev server is not running: the page
    // fails and says so in the log, as other sources do, and the engine goes on.
    let closed = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let nowhere = format!("http://localhost:{closed}/alert?token=x");
    engine.set_browser_url(browser, Some(nowhere)).unwrap();
    engine.attach_preview(preview, view, (640, 360)).unwrap();
    run(&mut engine, Duration::from_secs(2));
    engine.detach_preview(preview);

    // The last browser source goes, and with it every page.
    engine.remove_source(browser).unwrap();
    run(&mut engine, Duration::from_secs(1));
    let left = |engine: &mut Engine| {
        let now = web_processes();
        let left = now.iter().filter(|(pid, ..)| ours.contains(pid)).count();
        run(engine, Duration::from_millis(200));
        left
    };
    let gone = Instant::now() + Duration::from_secs(10);
    let mut remaining = left(&mut engine);
    while remaining > 0 && Instant::now() < gone {
        remaining = left(&mut engine);
    }
    println!("native_browser: {remaining} web engine processes left after the last page closed");
    // WebKit keeps its processes for the app's own WebView; WebView2's are this engine's alone.
    #[cfg(windows)]
    assert_eq!(
        remaining, 0,
        "WebView2's processes outlive the last browser source"
    );
    engine.stop_media();
    run(&mut engine, Duration::from_millis(500));
    println!("native_browser: ok");
}
