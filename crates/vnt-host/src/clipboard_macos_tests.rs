use super::*;
struct Link {
    registrations: Vec<ClipboardRegistration>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}
impl Drop for Link {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}
fn connect(a: &Arc<ClipboardService>, b: &Arc<ClipboardService>) -> Link {
    connect_with_capabilities(a, b, vnt_proto::platform_capabilities())
}
fn connect_with_capabilities(
    a: &Arc<ClipboardService>,
    b: &Arc<ClipboardService>,
    capabilities: u32,
) -> Link {
    let endpoint = |service: &Arc<ClipboardService>| {
        let (control_tx, control) = mpsc::channel(128);
        let (file_tx, files) = mpsc::channel(OUT_QUEUE);
        let (input, in_rx) = mpsc::channel(INBOUND_QUEUE);
        let registration = service.register(SessionSpec {
            capabilities,
            session_id: 1,
            control_tx,
            file_tx,
            in_rx,
            session_cancel: CancellationToken::new(),
            sink: Arc::new(vnt_proto::NoopEventSink),
            enabled: true,
        });
        (registration, control, files, input)
    };
    let (ar, ac, af, ai) = endpoint(a);
    let (br, bc, bf, bi) = endpoint(b);
    fn route(
        mut c: mpsc::Receiver<ControlMessage>,
        mut f: mpsc::Receiver<ControlMessage>,
        s: Arc<ClipboardService>,
        k: u64,
        i: mpsc::Sender<ControlMessage>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let msg = tokio::select! { biased; m=c.recv()=>m, m=f.recv()=>m };
                let Some(msg) = msg else {
                    break;
                };
                if dispatch_inbound(&s, k, &i, msg).await.is_err() {
                    break;
                }
            }
        })
    }
    let tasks = vec![
        route(ac, af, b.clone(), br.key(), bi),
        route(bc, bf, a.clone(), ar.key(), ai),
    ];
    Link {
        registrations: vec![ar, br],
        tasks,
    }
}
async fn offer(service: &ClipboardService, key: u64) -> FileOfferInfo {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(info) = service.file_offer(key) {
                return info;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap()
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn save_uses_live_protocol_and_offer_survives_without_native_owner() {
    // Neither side installs a native clipboard provider. The session owns the
    // received offer, including Save-only batches and late window subscriptions.
    let source = ClipboardService::with_writer(Arc::new(|_, _| {}));
    let target = ClipboardService::with_writer(Arc::new(|_, _| {}));
    let link = connect(&source, &target);
    let key = link.registrations[1].key();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("目录");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("empty"), []).unwrap();
    std::fs::write(root.join("data"), vec![42; 90_000]).unwrap();
    source.offer_paths(&[root]).unwrap();
    let info = offer(&target, key).await;
    let dest = tempfile::tempdir().unwrap();
    let path = dest.path().to_path_buf();
    let save = target.clone();
    let saved = tokio::task::spawn_blocking(move || save.save_files(key, info.offer_id, &path))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        std::fs::read(saved[0].join("data")).unwrap(),
        vec![42; 90_000]
    );
    assert_eq!(std::fs::metadata(saved[0].join("empty")).unwrap().len(), 0);
    assert!(target.file_offer(key).is_some());
    assert!(target
        .save_files(key, info.offer_id + 1, dest.path())
        .is_err());
    source.on_local_change(ClipboardContent::Text("replaced".into()));
    tokio::time::timeout(Duration::from_secs(2), async {
        while target.file_offer(key).is_some() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    assert!(target.save_files(key, info.offer_id, dest.path()).is_err());
}
#[tokio::test]
async fn disabling_or_disconnecting_invalidates_pending_save() {
    let a = ClipboardService::with_writer(Arc::new(|_, _| {}));
    let b = ClipboardService::with_writer(Arc::new(|_, _| {}));
    let link = connect(&a, &b);
    let key = link.registrations[1].key();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data");
    std::fs::write(&path, b"data").unwrap();
    a.offer_paths(&[path]).unwrap();
    let info = offer(&b, key).await;
    b.set_session_enabled(key, false);
    assert!(b.file_offer(key).is_none());
    assert!(b.save_files(key, info.offer_id, dir.path()).is_err());
    drop(link);
    assert!(b.file_offer(key).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finder_drop_pastes_only_in_the_selected_connection_and_streams_the_files() {
    let source = ClipboardService::with_writer(Arc::new(|_, _| {}));
    let target = ClipboardService::with_writer(Arc::new(|_, _| {}));
    let other = ClipboardService::with_writer(Arc::new(|_, _| {}));
    let link = connect(&source, &target);
    let second = connect(&source, &other);
    let key = link.registrations[0].key();
    let other_key = second.registrations[1].key();
    target.allow_remote_paste(link.registrations[1].key());
    let (tx, mut pasted) = mpsc::unbounded_channel();
    *target.inner.file_paste_writer.lock().unwrap() =
        Some(Arc::new(move |manifest, provider, valid| {
            assert!(valid());
            let files = vnt_clip::files::CachedFiles::new(manifest, provider).paste()?;
            tx.send(files).unwrap();
            Ok(())
        }));

    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original");
    std::fs::write(&original, b"clipboard").unwrap();
    source.offer_paths(&[original]).unwrap();
    let previous = offer(&other, other_key).await;
    let root = dir.path().join("目录 1");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("empty"), []).unwrap();
    let data = dir.path().join("报告.bin");
    let bytes: Vec<u8> = (0..90_000).map(|n| (n % 251) as u8).collect();
    std::fs::write(&data, &bytes).unwrap();

    let prepared = source.prepare_file_drop(key, &[root, data]).unwrap();
    let entry = prepared.entry.clone();
    let request = prepared
        .send(|connection, files| {
            assert_eq!(connection, key);
            entry.control(ControlMessage::ClipboardPaste(pb::ClipboardPaste {
                request_id: 1,
                files: Some(files),
                ..Default::default()
            }))?;
            Ok(1)
        })
        .unwrap();
    assert_eq!(request, Some(1));
    let saved = tokio::time::timeout(Duration::from_secs(5), pasted.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.paths.len(), 2);
    let parent = saved.paths[0].parent().unwrap();
    assert_eq!(std::fs::read(parent.join("报告.bin")).unwrap(), bytes);
    assert_eq!(
        std::fs::metadata(parent.join("目录 1/empty"))
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        other.file_offer(other_key).unwrap().offer_id,
        previous.offer_id
    );
    assert!(pasted.try_recv().is_err());
}

#[tokio::test]
async fn drop_is_cancelled_on_channel_changes_and_older_hosts_only_get_a_manifest() {
    let source = ClipboardService::with_writer(Arc::new(|_, _| {}));
    let target = ClipboardService::with_writer(Arc::new(|_, _| {}));
    let link =
        connect_with_capabilities(&source, &target, vnt_proto::CAP_TEXT | vnt_proto::CAP_FILES);
    let key = link.registrations[0].key();
    let dir = tempfile::tempdir().unwrap();
    let files = [dir.path().join("data")];
    std::fs::write(&files[0], b"data").unwrap();
    let pending = source.prepare_file_drop(key, &files).unwrap();
    source.control_changed(key, false);
    assert!(source.prepare_file_drop(key, &files).is_err());
    source.control_changed(key, true);
    assert!(pending.send(|_, _| unreachable!()).is_err());
    source.set_session_enabled(key, false);
    assert!(source.prepare_file_drop(key, &files).is_err());
    source.set_session_enabled(key, true);
    let pending = source.prepare_file_drop(key, &files).unwrap();
    assert_eq!(pending.send(|_, _| unreachable!()).unwrap(), None);
    assert_eq!(
        offer(&target, link.registrations[1].key()).await.name,
        "data"
    );
    let pending = source.prepare_file_drop(key, &files).unwrap();
    source.transport_changed(key, false);
    source.transport_changed(key, true);
    assert!(pending.send(|_, _| unreachable!()).is_err());
    let pending = source.prepare_file_drop(key, &files).unwrap();
    drop(link);
    assert!(pending.send(|_, _| unreachable!()).is_err());
}
