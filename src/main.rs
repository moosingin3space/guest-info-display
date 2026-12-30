use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use bytes::Bytes;
use chrono::Local;
use freya::prelude::*;
use freya::winit::window::Fullscreen;
use iroh::EndpointId;

mod audio_devices;
mod inhibitor;
mod layout;
mod multi_screen;
mod persistence;
mod qr_code;
mod settings_dialog;
mod spotify;
mod video;

/// Whichever task tree is producing `(state, events)` for the UI consumer.
/// Holding the appropriate variant keeps that backend alive; replacing it
/// (e.g. on role switch) drops the previous handles and aborts their tasks.
enum BackendHandle {
    Primary(spotify::SpotifyHandle),
    Reflection(multi_screen::ReflectionHandle),
}

/// Everything the UI shows or acts on. Owned by the root component as a
/// single `State<Model>`; tasks and event handlers mutate it through
/// `write()`, which re-renders every component that read it.
pub struct Model {
    db: persistence::Database,
    wifi_creds: Option<persistence::WifiCredentials>,
    role: persistence::Role,
    hide_titlebar: bool,
    /// Stable iroh identity for this device. Surfaced in the UI so users can
    /// recognize each instance when pairing primaries and reflections.
    endpoint_id: EndpointId,
    /// Active backend producing the spotify event stream. `None` when role is
    /// reflection but no primary is paired yet — the UI shows the "Primary
    /// unavailable" empty state in that case.
    backend: Option<BackendHandle>,
    /// iroh endpoint + RPC service. Identity is symmetric across roles, so we
    /// keep one runtime alive for the lifetime of the model regardless of role.
    multi_screen: multi_screen::MultiScreenHandle,
    /// Pending pairing approval requests from unknown peers. Head is rendered
    /// as a popup; user clicks Approve/Reject to advance.
    pending_approvals: VecDeque<multi_screen::PendingApproval>,
    /// Live discovery + paired-peer state surfaced to the settings dialog.
    pairing: settings_dialog::PairingState,
    current_track: Option<spotify::SpotifyTrackInfo>,
    queue: Vec<spotify::SpotifyTrackInfo>,
    /// Encoded cover art keyed by URL. `ImageViewer` decodes and caches it.
    covers: HashMap<String, Bytes>,
    is_playing: bool,
    /// Reflection-only: tracks whether the active subscription has delivered
    /// a snapshot recently. `false` after the session drops; flipped back to
    /// `true` on the next snapshot. Always `true` in primary role.
    connected: bool,
    /// Active layout document, plus anything wrong with the file that produced
    /// it. Owned by the model so a hot reload is just a `write()` away from a
    /// re-render.
    layout: layout::LayoutState,
    /// Image bytes for the `image` nodes of the active document. A primary
    /// reads these off disk beside `layout.kdl`; a reflection receives them
    /// from its primary and never reads its own.
    assets: layout::assets::Assets,
    /// Result of the last import attempt, shown in settings until the next
    /// one. Lives on the model rather than in the dialog because the portal
    /// thread outlives the dialog that started it.
    layout_import: Option<(String, Vec<String>)>,
    inhibitor: inhibitor::Inhibitor,
    /// Listener forwarding the active backend's events into the model.
    spotify_task: Option<TaskHandle>,
    /// Reflection-only: listener applying layouts pushed by the primary.
    layout_task: Option<TaskHandle>,
}

impl Model {
    fn new() -> Self {
        let db = persistence::Database::open().expect("failed to open settings database");
        let wifi_creds = db.wifi_credentials().ok().flatten();
        let role = db.role().expect("failed to load role");
        let hide_titlebar = db.hide_titlebar().unwrap_or(false);
        // Reflections render whatever their primary last sent, across reboots.
        let mirrored_layout = db.mirrored_layout().ok().flatten();

        let secret = db.node_secret().expect("failed to load iroh identity");
        let endpoint_id = secret.public();
        log::debug!("multi_screen: EndpointId = {endpoint_id}");
        let multi_screen = multi_screen::start(secret);

        let inbound_paired = db
            .paired_peers(persistence::Direction::Inbound)
            .unwrap_or_default();
        // Seed the inbound trusted set from already-paired reflections so they
        // can subscribe right after startup.
        let inbound_ids: HashSet<_> = inbound_paired.iter().map(|p| p.endpoint_id).collect();
        multi_screen.seed_inbound_trusted(inbound_ids);

        let pairing = settings_dialog::PairingState {
            paired_primary: db.paired_primary().ok().flatten(),
            paired_reflections: inbound_paired,
            discovered_primaries: HashSet::new(),
        };

        let layout = layout::LayoutState::startup(
            matches!(role, persistence::Role::Primary),
            mirrored_layout,
        );
        // A primary can read its images immediately; a reflection only knows
        // which ones to expect until its primary sends them.
        let assets = match role {
            persistence::Role::Primary => {
                layout::assets::Assets::from_disk(&layout.active.doc.root, &layout::config_dir())
            }
            persistence::Role::Reflection => {
                layout::assets::Assets::expecting(&layout.active.doc.root)
            }
        };

        Self {
            db,
            wifi_creds,
            role,
            hide_titlebar,
            endpoint_id,
            backend: None,
            multi_screen,
            pending_approvals: VecDeque::new(),
            pairing,
            current_track: None,
            queue: Vec::new(),
            covers: HashMap::new(),
            is_playing: false,
            connected: true,
            layout,
            assets,
            layout_import: None,
            inhibitor: inhibitor::Inhibitor::new(),
            spotify_task: None,
            layout_task: None,
        }
    }
}

/// Tear down whatever backend is running and start the one matching the
/// model's role and the persisted audio-device selection. Called on role
/// change, on audio-device change, and at startup.
fn rebuild_backend(mut model: State<Model>) {
    let mut m = model.write();
    // Drop in-flight work first. Dropping the BackendHandle closes the
    // backend's shutdown channel — Primary exits the librespot discovery
    // loop and releases the rodio sink; Reflection cancels the dial loop.
    // Cancelling the listener task means no late updates land in the model.
    if let Some(task) = m.spotify_task.take() {
        task.cancel();
    }
    if let Some(task) = m.layout_task.take() {
        task.cancel();
    }
    m.backend = None;

    m.current_track = None;
    m.queue.clear();
    m.covers.clear();
    m.is_playing = false;
    // Primaries are always "connected" (they generate their own state).
    // Reflections start disconnected and flip on the first snapshot.
    m.connected = matches!(m.role, persistence::Role::Primary);
    m.inhibitor.set(inhibitor::Source::Spotify, false);
    video::sync::set_mode(match m.role {
        persistence::Role::Primary => video::sync::Mode::Lead,
        persistence::Role::Reflection => video::sync::Mode::Follow,
    });

    let new_backend = match m.role {
        persistence::Role::Primary => {
            let device_id = m.endpoint_id.fmt_short().to_string();
            let audio_device =
                m.db.audio_device_name()
                    .expect("failed to load audio device name");
            Some(BackendHandle::Primary(spotify::start(
                device_id,
                audio_device,
            )))
        }
        persistence::Role::Reflection => m.db.paired_primary().ok().flatten().map(|primary| {
            BackendHandle::Reflection(m.multi_screen.start_reflection(primary.endpoint_id))
        }),
    };

    if let Some(backend) = new_backend {
        let (state, events) = match &backend {
            BackendHandle::Primary(h) => (h.state.clone(), h.events.clone()),
            BackendHandle::Reflection(h) => (h.state.clone(), h.events.clone()),
        };
        if let BackendHandle::Reflection(h) = &backend {
            let layouts = h.layouts.clone();
            m.layout_task = Some(spawn_forever(layout_listener(model, layouts)));
        }
        m.backend = Some(backend);
        // Not tied to the calling component: rebuilds are triggered from the
        // settings dialog, which unmounts when it closes.
        m.spotify_task = Some(spawn_forever(spotify_listener(model, state, events)));
    }

    // A fresh primary has reflections to tell about its layout, and a device
    // that has just become one has a layout they have never seen.
    publish_layout(&mut m);
    publish_wifi(&m);
}

/// Push the Wi-Fi network to every reflection — if we are the primary — so
/// their QR codes offer the same one. A no-op on a reflection.
fn publish_wifi(m: &Model) {
    if matches!(m.role, persistence::Role::Primary) {
        m.multi_screen.broadcast_wifi(m.wifi_creds.clone());
    }
}

/// Re-read the active document's images, and push document and images to every
/// reflection — if we are the primary.
///
/// Called after anything that changes the active document — startup, a hot
/// reload, an import, the reload button, a role switch — so there is one place
/// that decides what reflections see. Reading the assets here rather than at
/// each call site is the same argument: a document and its images change
/// together, so there is no window where the screen shows one and the wire
/// carries the other. A no-op on a reflection, which has nothing of its own to
/// publish.
fn publish_layout(m: &mut Model) {
    if !matches!(m.role, persistence::Role::Primary) {
        return;
    }

    let assets =
        layout::assets::Assets::from_disk(&m.layout.active.doc.root, &layout::config_dir());
    m.assets = assets;
    video::sync::clear();

    let source = m.layout.active.text.clone();
    let bundle: Vec<(String, Vec<u8>)> = m
        .assets
        .iter()
        .map(|(path, asset)| (path.clone(), asset.bytes.to_vec()))
        .collect();
    let videos = m.assets.video_files();
    m.multi_screen.broadcast_layout(source, bundle, videos);
}

/// Apply a layout the primary pushed us, and remember it across reboots.
///
/// Assets arrive on the same channel, right behind the document that names
/// them. They are deliberately not persisted — a cold boot renders the cached
/// document with placeholders until the primary replays them on subscribe,
/// which keeps the cache-invalidation story to "there isn't one".
async fn layout_listener(
    mut model: State<Model>,
    layouts: async_channel::Receiver<multi_screen::LayoutUpdate>,
) {
    while let Ok(update) = layouts.recv().await {
        let mut m = model.write();
        match update {
            multi_screen::LayoutUpdate::Document(source) => {
                if m.layout.active.text == source {
                    // Re-sent on every reconnect; nothing to do if it has not
                    // changed. The assets behind it are re-sent too and land
                    // in the store we already have.
                    continue;
                }
                m.layout.apply(&source, layout::Source::Mirrored);
                // A new document names a new set of images. Start expecting
                // those rather than rendering the last party's photos.
                let assets = layout::assets::Assets::expecting(&m.layout.active.doc.root);
                m.assets = assets;
                video::sync::clear();
                if let Err(e) = m.db.set_mirrored_layout(Some(&source)) {
                    log::warn!("layout: cannot persist the mirrored layout: {e}");
                }
            }
            multi_screen::LayoutUpdate::Asset { path, encoded } => {
                m.assets.insert(path, bytes::Bytes::from(encoded));
            }
            multi_screen::LayoutUpdate::Video { path, file } => {
                m.assets.insert_video(path, file);
            }
            multi_screen::LayoutUpdate::VideoProgress {
                path,
                received,
                total,
            } => {
                m.assets.set_progress(path, received, total);
            }
            multi_screen::LayoutUpdate::Cue(cue) => video::sync::receive(cue),
            multi_screen::LayoutUpdate::Wifi(wifi) => {
                // Kept like the mirrored layout, so a cold boot shows the
                // last network the primary offered rather than none.
                let saved = match &wifi {
                    Some(creds) => m.db.set_wifi_credentials(creds),
                    None => m.db.clear_wifi_credentials(),
                };
                if let Err(e) = saved {
                    log::warn!("wifi: cannot persist the mirrored network: {e}");
                }
                m.wifi_creds = wifi;
            }
        }
    }
}

async fn spotify_listener(
    mut model: State<Model>,
    state: spotify::SharedSpotifyState,
    events: async_channel::Receiver<spotify::Event>,
) {
    while let Ok(event) = events.recv().await {
        let mut m = model.write();
        match event {
            spotify::Event::StateChanged => {
                if let Ok(sp) = state.lock() {
                    m.current_track = sp.current.clone();
                    m.queue = sp.queue.clone();
                    if sp.is_playing != m.is_playing {
                        m.is_playing = sp.is_playing;
                        m.inhibitor.set(inhibitor::Source::Spotify, sp.is_playing);
                    }
                    m.multi_screen.broadcast_state(sp.clone());
                }
            }
            spotify::Event::CoverLoaded(cover) => {
                m.multi_screen
                    .broadcast_cover(cover.url.clone(), cover.encoded.clone());
                m.covers.insert(cover.url, Bytes::from(cover.encoded));
            }
            spotify::Event::CoversCleared => {
                m.multi_screen.broadcast_covers_cleared();
                m.covers.clear();
            }
            spotify::Event::ConnectionLost => {
                m.connected = false;
                // is_playing was already cleared via the preceding
                // StateChanged, which also released the inhibit; nothing
                // else to do here.
            }
            spotify::Event::ConnectionRestored => {
                m.connected = true;
            }
        }
    }
}

/// Persist the settings dialog's values and apply whatever changed.
fn save_settings(
    mut model: State<Model>,
    values: settings_dialog::DialogValues,
    platform: &Platform,
) {
    let needs_rebuild = {
        let mut m = model.write();
        let role_changed = values.role != m.role;
        if role_changed {
            m.db.set_role(values.role).ok();
            m.role = values.role;
        }

        // A reflection's network is its primary's; the dialog doesn't offer it.
        if matches!(m.role, persistence::Role::Primary) {
            m.db.set_wifi_credentials(&values.wifi).ok();
            m.wifi_creds = Some(values.wifi);
            publish_wifi(&m);
        }

        let prev_audio = m.db.audio_device_name().ok().flatten();
        let audio_changed = prev_audio != values.audio_device;
        if audio_changed {
            m.db.set_audio_device_name(values.audio_device.as_deref())
                .ok();
        }

        if values.hide_titlebar != m.hide_titlebar {
            m.db.set_hide_titlebar(values.hide_titlebar).ok();
            m.hide_titlebar = values.hide_titlebar;
            let decorations = !values.hide_titlebar;
            platform.with_window(None, move |window| window.set_decorations(decorations));
        }

        role_changed || audio_changed
    };
    if needs_rebuild {
        rebuild_backend(model);
    }
}

/// Ask `primary_id` to accept this device as a reflection; on acceptance,
/// persist the pairing and switch the backend over to it.
fn pair_with(model: State<Model>, primary_id: EndpointId) {
    let recv = model
        .peek()
        .multi_screen
        .request_pairing(primary_id, local_hostname());
    spawn_forever(async move {
        let mut model = model;
        let response = match recv.recv().await {
            Ok(Some(r)) => r,
            _ => {
                log::warn!("pairing: no response from primary");
                return;
            }
        };
        if !matches!(response, multi_screen::PairingResponse::Accepted) {
            log::info!("pairing: rejected by primary");
            return;
        }
        {
            let mut m = model.write();
            let label = format!("Primary {}", primary_id.fmt_short());
            if let Err(e) =
                m.db.add_paired_peer(primary_id, &label, persistence::Direction::Outbound)
            {
                log::warn!("pairing: persist failed: {e}");
                return;
            }
            m.pairing.paired_primary = Some(persistence::PairedPeer {
                endpoint_id: primary_id,
                friendly_name: label,
                direction: persistence::Direction::Outbound,
            });
        }
        // Watches layout.kdl for the lifetime of the app.
        spawn(layout::watch::run(model));

        rebuild_backend(model);
    });
}

fn remove_reflection(mut model: State<Model>, id: EndpointId) {
    let mut m = model.write();
    if let Err(e) = m.db.remove_paired_peer(id) {
        log::warn!("remove reflection: persist failed: {e}");
        return;
    }
    m.multi_screen.remove_inbound_trusted(id);
    m.multi_screen.disconnect_subscriber(id);
    m.pairing.paired_reflections.retain(|p| p.endpoint_id != id);
}

fn forget_primary(mut model: State<Model>) {
    {
        let mut m = model.write();
        if let Ok(Some(p)) = m.db.paired_primary()
            && let Err(e) = m.db.remove_paired_peer(p.endpoint_id)
        {
            log::warn!("forget primary: persist failed: {e}");
            return;
        }
        m.pairing.paired_primary = None;
    }
    rebuild_backend(model);
}

/// Open the file-chooser portal and install whatever the host picks.
///
/// The portal call happens on its own thread; this only forwards the outcome
/// into the model. `spawn_forever` because the settings dialog unmounts as
/// soon as the chooser takes focus, and the result still has to land.
fn import_layout(model: State<Model>) {
    let (tx, rx) = async_channel::bounded(1);
    layout::import::import(tx);
    spawn_forever(async move {
        let mut model = model;
        let Ok(outcome) = rx.recv().await else {
            return;
        };
        let installed = matches!(outcome, layout::import::Outcome::Installed { .. });
        let (summary, details) = layout::import::describe(&outcome);

        let mut m = model.write();
        if installed {
            m.layout.reload();
            publish_layout(&mut m);
        }
        m.layout_import = (!summary.is_empty()).then_some((summary, details));
    });
}

/// Open an image-filtered chooser for one `image` path the document names but
/// the config directory does not have.
///
/// Same thread-and-channel shape as [`import_layout`], and the same reason for
/// `spawn_forever`: the settings dialog unmounts as soon as the chooser takes
/// focus, and the result still has to land.
fn locate_asset(model: State<Model>, target: String) {
    let (tx, rx) = async_channel::bounded(1);
    layout::import::locate(target, tx);
    spawn_forever(async move {
        let mut model = model;
        let Ok(outcome) = rx.recv().await else {
            return;
        };
        let located = matches!(outcome, layout::import::Outcome::Located { .. });
        let (summary, details) = layout::import::describe(&outcome);

        let mut m = model.write();
        if located {
            // The document has not changed, only what is beside it — so this
            // re-reads the assets and re-broadcasts rather than re-parsing.
            publish_layout(&mut m);
        }
        m.layout_import = (!summary.is_empty()).then_some((summary, details));
    });
}

/// Re-read `layout.kdl` now rather than waiting for the poll interval.
fn reload_layout(mut model: State<Model>) {
    let mut m = model.write();
    m.layout.reload();
    publish_layout(&mut m);
}

/// Apply a layout read from the file, and tell the reflections. Called by the
/// watcher; goes through here rather than touching `layout` directly so the
/// broadcast can't be forgotten.
fn apply_layout_source(mut model: State<Model>, source: &str) {
    let mut m = model.write();
    m.layout.apply(source, layout::Source::File);
    publish_layout(&mut m);
}

/// The layout file went away: fall back to the built-in one, and mirror that.
fn use_built_in_layout(mut model: State<Model>) {
    let mut m = model.write();
    m.layout.use_built_in();
    publish_layout(&mut m);
}

/// Write the built-in layout to the config path so a host has something that
/// already works to edit. Refuses nothing here — the dialog asks for
/// confirmation before calling this when a file is already there.
fn copy_default_layout(mut model: State<Model>) {
    if let Err(e) = layout::write_layout(layout::default_source()) {
        log::warn!(
            "layout: cannot write {}: {e}",
            layout::layout_path().display()
        );
        return;
    }
    let mut m = model.write();
    m.layout.reload();
    publish_layout(&mut m);
}

fn reject_pending_approval(mut model: State<Model>) {
    if let Some(approval) = model.write().pending_approvals.pop_front() {
        let _ = approval
            .respond
            .send(multi_screen::PairingResponse::Rejected);
    }
}

fn approve_pending_approval(mut model: State<Model>) {
    let mut m = model.write();
    let Some(approval) = m.pending_approvals.pop_front() else {
        return;
    };
    let endpoint_id = approval.endpoint_id;
    let friendly_name = approval.friendly_name.clone();
    if let Err(e) =
        m.db.add_paired_peer(endpoint_id, &friendly_name, persistence::Direction::Inbound)
    {
        log::warn!("approval: persist failed: {e}");
    } else {
        let reflections = &mut m.pairing.paired_reflections;
        reflections.retain(|p| p.endpoint_id != endpoint_id);
        reflections.push(persistence::PairedPeer {
            endpoint_id,
            friendly_name,
            direction: persistence::Direction::Inbound,
        });
    }
    m.multi_screen.add_inbound_trusted(endpoint_id);
    let _ = approval
        .respond
        .send(multi_screen::PairingResponse::Accepted);
}

/// Best-effort hostname lookup for use as the default `friendly_name` in the
/// pairing handshake. Falls back through `$HOSTNAME` → `/etc/hostname` → a
/// generic literal so it always returns something sensible.
fn local_hostname() -> String {
    if let Ok(name) = std::env::var("HOSTNAME") {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(contents) = std::fs::read_to_string("/etc/hostname") {
        let trimmed = contents.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "Reflection".to_string()
}

/// Width the layout was originally tuned for. The Pi-class panels we ship to
/// run around this; anything wider scales up proportionally.
const DESIGN_WIDTH: f32 = 1280.0;

/// Scale the whole UI up on larger-than-design monitors. Freya's per-window
/// zoom multiplies the scale factor, so text, spacing and the built-in
/// components all grow together and layout code can use plain design sizes.
///
/// The layout's `max-scale` caps it, so that by default a 4K monitor doesn't
/// blow up to absurd sizes.
fn use_ui_zoom(model: State<Model>) {
    let platform = Platform::get();
    let max_scale = use_memo(move || model.read().layout.active.doc.theme.max_scale);
    use_side_effect(move || {
        // Subscribe to resizes. The width itself is read from winit, in
        // physical pixels, so HiDPI panels (scale_factor > 1) also count as
        // "larger" and the zoom we apply can't feed back into the input.
        let _ = *platform.root_size.read();
        let max_scale = *max_scale.read();
        let _ = platform.post_callback(move |window_id, ctx| {
            if let Some(window) = ctx.windows_mut().get_mut(&window_id) {
                let physical_width = window.window().inner_size().width as f32;
                window.set_user_zoom((physical_width / DESIGN_WIDTH).clamp(1.0, max_scale));
            }
        });
    });
}

/// Popup chrome only — the layout document owns every other color.
const MUTED_TEXT: (u8, u8, u8, u8) = (255, 255, 255, 140);

fn app() -> impl IntoElement {
    use_init_theme(dark_theme);
    let model = use_state(Model::new);
    let now = use_state(Local::now);
    let settings_open = use_state(|| false);
    use_ui_zoom(model);

    use_hook(move || {
        // A primary's video players publish cues here; they go out to every
        // reflection. Harmless on a reflection, whose players never publish.
        let (cue_tx, cue_rx) = async_channel::bounded(32);
        video::sync::set_outbox(cue_tx);
        spawn(async move {
            while let Ok(cue) = cue_rx.recv().await {
                model.peek().multi_screen.broadcast_cue(cue);
            }
        });

        let (approvals_rx, discovered_rx) = {
            let m = model.peek();
            (m.multi_screen.approvals(), m.multi_screen.discovered())
        };

        spawn(async move {
            let mut model = model;
            while let Ok(approval) = approvals_rx.recv().await {
                model.write().pending_approvals.push_back(approval);
            }
        });

        spawn(async move {
            let mut model = model;
            while let Ok(node) = discovered_rx.recv().await {
                let known = model
                    .peek()
                    .pairing
                    .discovered_primaries
                    .contains(&node.endpoint_id);
                if !known {
                    model
                        .write()
                        .pairing
                        .discovered_primaries
                        .insert(node.endpoint_id);
                }
            }
        });

        // Clock: updates the displayed time as each second begins, rather
        // than one second after the last update, which would drift until it
        // skipped one. Screens side by side also tick, and reach midnight,
        // together.
        spawn(async move {
            let mut now = now;
            let mut awake = false;
            loop {
                let into_second = u64::from(Local::now().timestamp_subsec_millis() % 1000);
                tokio::time::sleep(Duration::from_millis(1000 - into_second)).await;
                now.set(Local::now());

                let m = model.peek();
                let wanted = layout::render::keeps_awake(&m.layout.active.doc, &m, Local::now());
                if wanted != awake {
                    awake = wanted;
                    m.inhibitor.set(inhibitor::Source::Layout, awake);
                }
            }
        });

        // Watches layout.kdl for the lifetime of the app.
        spawn(layout::watch::run(model));

        rebuild_backend(model);
    });

    let m = model.read();
    let approval = approval_popup(model, &m);

    // Everything a guest sees comes from the layout document. The popups below
    // are chrome: always present, never configurable, so a layout can't lay
    // the settings dialog out of existence.
    layout::render::render(&m.layout.active.doc, &m, *now.read(), settings_open)
        .on_global_key_down(move |e: Event<KeyboardEventData>| {
            // The keyboard way into settings, independent of the layout.
            if e.modifiers.contains(Modifiers::CONTROL)
                && matches!(&e.key, Key::Character(c) if c == ",")
            {
                let mut settings_open = settings_open;
                settings_open.set(true);
            }
        })
        .child(approval)
        .child(
            Popup::new()
                .on_close_request(move |_| {
                    let mut settings_open = settings_open;
                    settings_open.set(false);
                })
                .maybe_child(
                    settings_open
                        .read()
                        .then(|| settings_dialog::SettingsDialog {
                            model,
                            open: settings_open,
                        }),
                ),
        )
}

fn approval_popup(model: State<Model>, m: &Model) -> Popup {
    // No close request handler: like a modal, the only way out is a decision.
    let children: Vec<Element> = match m.pending_approvals.front() {
        None => Vec::new(),
        Some(approval) => vec![
            PopupTitle::new("Pair this device?".to_string()).into(),
            PopupContent::new()
                .child(
                    rect()
                        .spacing(4.)
                        .child(approval.friendly_name.clone())
                        .child(
                            label()
                                .font_size(13.)
                                .color(MUTED_TEXT)
                                .text(approval.endpoint_id.fmt_short().to_string()),
                        ),
                )
                .into(),
            PopupButtons::new()
                .child(
                    Button::new()
                        .outline()
                        .on_press(move |_| reject_pending_approval(model))
                        .child("Reject"),
                )
                .child(
                    Button::new()
                        .filled()
                        .on_press(move |_| approve_pending_approval(model))
                        .child("Approve"),
                )
                .into(),
        ],
    };
    Popup::new().children(children)
}

fn main() {
    // Before anything spawns a thread: setting the environment is only sound
    // while the process is single-threaded. Freya defaults to Vulkan on Linux,
    // but zero-copy video imports frames on the EGL context of its OpenGL
    // renderer, so prefer that unless the user chose otherwise.
    if std::env::var_os("FREYA_RENDERER").is_none() {
        // SAFETY: no other thread exists yet.
        unsafe { std::env::set_var("FREYA_RENDERER", "opengl") };
    }

    pretty_env_logger::init();
    video::init();

    // Freya runs its own executor. The backends start their own runtimes;
    // this one only drives UI-side timers such as the clock.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("failed to start tokio runtime");
    let _guard = rt.enter();

    // Decorations are a window-creation attribute, so read this before
    // launch; later changes are applied live from the settings dialog.
    let hide_titlebar = persistence::Database::open()
        .ok()
        .and_then(|db| db.hide_titlebar().ok())
        .unwrap_or(false);

    // The sandbox exports FLATPAK_ID, which differs for the .Devel build; the
    // window's app ID has to match it for the desktop file to pick it up.
    let app_id =
        std::env::var("FLATPAK_ID").unwrap_or_else(|_| "xyz.mooshq.GuestInfoDisplay".into());

    // Steam's gaming mode runs games inside Gamescope, which exports these to
    // its clients (and Flatpak passes them through).
    let under_gamescope = std::env::var_os("GAMESCOPE_WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_CURRENT_DESKTOP")
            .is_ok_and(|desktop| desktop.to_ascii_lowercase().contains("gamescope"));

    launch(
        LaunchConfig::new().with_window(
            WindowConfig::new(app)
                .with_title("Guest Info Display")
                .with_app_id(app_id)
                .with_size(1280., 800.)
                .with_background((10, 16, 51))
                .with_decorations(!hide_titlebar)
                .with_window_attributes(move |attributes, _| {
                    // Gamescope letterboxes a window to keep its aspect
                    // ratio, so a 16:10 window never fills a 16:9 TV.
                    if under_gamescope {
                        attributes.with_fullscreen(Some(Fullscreen::Borderless(None)))
                    } else {
                        attributes
                    }
                }),
        ),
    )
}
