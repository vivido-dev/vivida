//! Drive real AppKit update dialogs against test-only manifest and download results.

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use block2::RcBlock;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSAlertFirstButtonReturn, NSApplication, NSModalPanelRunLoopMode};
    use objc2_foundation::{NSArray, NSRunLoop};
    use vivido::update::{UpdateEvent, UpdateManifest, UpdateService};
    use vivido::{
        Event, EventSink, EventType, HeadlessLoop, LoopHandle, Processor, UiConfig, WindowOptions,
    };
    use winit::dpi::PhysicalSize;

    if std::env::args().any(|arg| arg == "--list") {
        println!("macos_update: test");
        return;
    }
    if !std::env::args().any(|arg| arg == "--ignored") {
        println!("macos_update: ignored (requires an AppKit desktop; pass --ignored)");
        return;
    }
    // A failed AppKit response should fail the regression instead of leaving a modal run loop.
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(40));
        eprintln!("macos_update timed out");
        std::process::exit(1);
    });
    fn answer(code: isize) -> Arc<AtomicBool> {
        let answered = Arc::new(AtomicBool::new(false));
        let mark = Arc::clone(&answered);
        let block = RcBlock::new(move || {
            let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
            if app.modalWindow().is_some() {
                mark.store(true, Ordering::Relaxed);
                app.stopModalWithCode(code);
            }
        });
        // SAFETY: this mode is an AppKit constant. The block captures only a scalar and an
        // atomic and is scheduled on the main thread, where it can answer only this process.
        unsafe {
            NSRunLoop::mainRunLoop()
                .performInModes_block(&NSArray::from_slice(&[NSModalPanelRunLoopMode]), &block);
        }
        answered
    }
    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    app.finishLaunching();
    let (sink, events) = EventSink::headless();
    let mut processor =
        Processor::new_headless(UiConfig::default(), Default::default(), sink.clone());
    let display = HeadlessLoop::new(PhysicalSize::new(640, 480), 1.);
    let mut options = WindowOptions::default();
    options
        .terminal_options
        .set_command(&vivido::config::ui_config::Program::WithArgs {
            program: "/bin/sleep".into(),
            args: vec!["120".into()],
        });
    let first = processor
        .create_hosted_pane(LoopHandle::Headless(&display), options.clone())
        .unwrap();
    let second = processor
        .create_hosted_pane(LoopHandle::Headless(&display), options)
        .unwrap();
    let (service, fixtures) = UpdateService::new_mocked();
    processor.set_update_service(service);

    let manifest: UpdateManifest = serde_json::from_value(serde_json::json!({
        "schema": 1, "product": "vivido", "version": "999.3.2", "publishedUtc": "2026-11-27",
        "asset": {"name":"fixture.pkg", "url":"https://example.invalid/fixture.pkg",
                  "sha256":"0".repeat(64), "bytes":1, "kind":"pkg", "teamId":"TESTFIX123"}
    }))
    .unwrap();
    let pump = |processor: &mut Processor| {
        assert!(processor.pump_headless_with_max_wait(&events, &display, Duration::ZERO));
    };
    let banners = |processor: &Processor| {
        [first, second].map(|id| {
            processor
                .window(id)
                .unwrap()
                .message_buffer
                .message()
                .map(|m| m.raw_text().to_owned())
        })
    };
    let event = |event| {
        sink.send_event(Event::new(EventType::Update(event), Some(first)))
            .unwrap();
    };
    // A valid startup check shares its availability notice across both panes.
    fixtures.set_manifest(Ok(manifest.clone()));
    processor.start_quiet_update_check();
    pump(&mut processor);
    let initial = banners(&processor);
    assert!(
        initial
            .iter()
            .all(|m| m.as_deref().is_some_and(|s| s.contains("999.3.2")))
    );

    // A manual download prompt canceled by the user leaves both banners intact.
    fixtures.set_manifest(Ok(manifest.clone()));
    let cancel = answer(NSAlertFirstButtonReturn + 2);
    event(UpdateEvent::CheckRequested);
    pump(&mut processor);
    assert!(cancel.load(Ordering::Relaxed));
    assert_eq!(banners(&processor), initial);

    // Actual validation rejects the manifest before the manual error dialog.
    let mut invalid = manifest.clone();
    invalid.asset.sha256 = "not a hash".into();
    fixtures.set_manifest(Ok(invalid));
    let acknowledge = answer(NSAlertFirstButtonReturn);
    event(UpdateEvent::CheckRequested);
    pump(&mut processor);
    assert!(acknowledge.load(Ordering::Relaxed));
    assert_eq!(banners(&processor), initial);

    // Separate dispatch from receipt here. Check and download workers report results with
    // no window ID, so both transitions must remember which pane initiated the request.
    let dispatch = |processor: &mut Processor, event: Event| {
        let (queue, one) = EventSink::headless();
        queue.send_event(event).unwrap();
        assert!(processor.pump_headless_with_max_wait(&one, &display, Duration::ZERO));
    };
    let next_result = || loop {
        let result = events.recv_timeout(Duration::from_secs(2)).unwrap();
        if matches!(result.payload(), EventType::Update(_)) {
            break result;
        }
    };
    let prepare_download = |processor: &mut Processor, manifest: UpdateManifest| {
        fixtures.set_manifest(Ok(manifest));
        // An absent fixture path can never launch an installer.
        fixtures.set_download(Ok(tempfile::tempdir().unwrap().path().join("absent.pkg")));
        dispatch(
            processor,
            Event::new(EventType::Update(UpdateEvent::CheckRequested), first),
        );
        let accept_download = answer(NSAlertFirstButtonReturn);
        dispatch(processor, next_result());
        assert!(accept_download.load(Ordering::Relaxed));
        let ready = next_result();
        assert!(matches!(
            ready.payload(),
            EventType::Update(UpdateEvent::Ready { .. })
        ));
        ready
    };
    let ready = prepare_download(&mut processor, manifest.clone());
    let refuse = answer(NSAlertFirstButtonReturn + 1);
    dispatch(&mut processor, ready);
    assert!(refuse.load(Ordering::Relaxed));
    let after_refusal = banners(&processor);
    assert!(
        after_refusal[0]
            .as_deref()
            .is_some_and(|s| s.contains("ready to install"))
    );
    assert_eq!(after_refusal[1], initial[1]);
    assert!(!display.exiting());

    // If the initiating window closes before readiness, keep the verified file for a later
    // request. Its survivor should see a confirmation only when it explicitly asks for one.
    let mut newer = manifest;
    newer.version = "999.3.3".parse().unwrap();
    let ready = prepare_download(&mut processor, newer);
    processor.close_window(first, false).unwrap();
    while processor.window(first).is_some() {
        pump(&mut processor);
    }
    dispatch(&mut processor, ready);
    let survivor = || Event::new(EventType::Update(UpdateEvent::InstallRequested), second);
    let refuse = answer(NSAlertFirstButtonReturn + 1);
    dispatch(&mut processor, survivor());
    assert!(refuse.load(Ordering::Relaxed));
    assert!(
        processor
            .window(second)
            .unwrap()
            .message_buffer
            .message()
            .unwrap()
            .raw_text()
            .contains("Vivido 999.3.3 is downloaded and ready")
    );
    processor.finish_headless();
}
