//! Routes and rendering.
//!
//! Routes follow `SPEC.md` §6.1: the UI lives under `/v/<slug>/…`, and the API under
//! `/api/v1/…`. The API grows a milestone at a time — sync in M5, the workspace, note index
//! and vault list in M7 — and anything not yet built is **absent rather than stubbed**,
//! because a route that answers is a route someone will build on.
//!
//! Every route that names a note or a vault goes through
//! [`AuthorizedVault`](crate::repository::AuthorizedVault) first. There is no unfiltered
//! listing helper in this module, and adding one would be the bug §6.4 enumerates
//! enforcement points to prevent.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{
    ConnectInfo, DefaultBodyLimit, Form, FromRequestParts, Path as AxumPath, Query, State,
};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use sha2::Digest;

use mb_core::Username;
use mb_core::html::Urls;

use crate::audit::{AuditAction, AuditEvent, AuditLog, AuditResult};
use crate::bookmarks::BookmarkStore;
use crate::create::{CreateError, CreateNote};
use crate::indexing::IndexRegistry;
use crate::rename::{Rename, RenameError};
use crate::repository::AuthorizedVault;
use crate::sync::{Announcement, ClientFrame, ConnectionId, ServerFrame, SyncRegistry, Wire};
use crate::titles::{NoteSummary, NoteTaskSummary, TitleCache};
use crate::trash::{TrashEntry, TrashError, TrashStore};
use crate::watch::{Changes, WatchSignal};
use crate::workspace::{DeviceId, WorkspaceStore};
use crate::{AccessFile, Error, Slug, Vault};

/// The vaults this server knows about, keyed by slug.
#[derive(Debug)]
pub struct AppState {
    vaults: RwLock<BTreeMap<Slug, Arc<Vault>>>,
    management: Option<onboarding::VaultManagement>,
    #[cfg(target_os = "linux")]
    discovery: vault_discovery::DiscoveryGate,
    #[cfg(target_os = "linux")]
    registration: vault_registration::RegistrationGate,
    #[cfg(target_os = "linux")]
    directory: shallow_directory::DirectoryGate,
    watchers: crate::watch::RuntimeWatchers,
    web_root: Option<PathBuf>,
    /// Server-owned storage (§4.1). Bookmarks live here rather than in a vault; see
    /// `bookmarks.rs` for why. `None` leaves the routes that need it answering as denied.
    data_dir: Option<PathBuf>,
    /// Gzipped bundle assets, so a 945 KB WebAssembly module is compressed once rather than
    /// once per visitor. See [`asset`].
    assets: RwLock<BTreeMap<PathBuf, CachedAsset>>,
    /// One graph/link/tag index per vault (§9.1), opened on first use and kept in step with
    /// the files by [`AppState::maintain_index`].
    indexes: IndexRegistry,
    media_manifest: Mutex<()>,
    /// Short-lived, per-uploader grants bridge upload and the note's next indexed save.
    media_uploads: Mutex<HashMap<(Slug, mb_core::Username, String), std::time::Instant>>,
    clip_budgets: Mutex<HashMap<(Slug, mb_core::Username), ClipBudget>>,
    share_budgets: Mutex<HashMap<String, ClipBudget>>,
    share_ip_budgets: Mutex<HashMap<IpAddr, ClipBudget>>,
    /// Device-code exchanges per client address (§6.8.1).
    device_budgets: Mutex<HashMap<IpAddr, ClipBudget>>,
    security: Security,
    /// Present only inside the desktop app: E34's admission and automatic sign-in (§7.6.2).
    desktop: Option<desktop::DesktopAccess>,
    /// Sign-in through the operator's identity provider (§6.8.2), when configured.
    oidc: Option<oidc::Oidc>,
    mcp: Option<mcp::Listener>,
    /// Each account's provider groups from its latest sign-in (M20b), attached to a vault's
    /// policy whenever it is read.
    user_groups: RwLock<UserGroups>,
}

/// Provider groups by account.
type UserGroups = BTreeMap<Username, std::collections::BTreeSet<mb_core::GroupName>>;

/// Turns stored group names into validated ones, dropping any that are not.
fn parse_groups(stored: BTreeMap<String, std::collections::BTreeSet<String>>) -> UserGroups {
    stored
        .into_iter()
        .filter_map(|(user, groups)| {
            let user = Username::parse(&user).ok()?;
            let groups = groups
                .iter()
                .filter_map(|group| mb_core::GroupName::parse(group).ok())
                .collect();
            Some((user, groups))
        })
        .collect()
}

/// One bundle asset, already compressed.
///
/// The stamp is what makes this safe to hold: Vite content-hashes every filename, so a
/// changed asset is a *different* URL and this map can only ever grow. A stamp is carried
/// anyway because `web_root` is a directory an operator controls, and a rebuilt bundle
/// dropped over an old one in place would otherwise be served from a stale entry forever.
#[derive(Debug, Clone)]
struct CachedAsset {
    stamp: FileStamp,
    /// `Bytes` rather than `Vec<u8>`: cloning it for a response is a reference count, so a
    /// cache hit copies nothing. A `Vec` would have meant memcpy-ing 360 KB per request,
    /// which is most of what the cache exists to avoid.
    gzip: axum::body::Bytes,
}

#[derive(Debug)]
struct Security {
    auth: Mutex<mb_auth::AuthDb>,
    /// Live per-vault policy. Re-read when `access.toml` changes on disk, so a revocation
    /// takes effect on the next frame rather than at the next restart.
    access: RwLock<BTreeMap<Slug, VaultAccess>>,
    audit: Option<AuditLog>,
    sync: SyncRegistry,
    /// Note titles for the quick switcher, per vault (§8.4, §21.2).
    titles: RwLock<BTreeMap<Slug, Arc<TitleCache>>>,
}

/// One vault's policy and the file state it was parsed from.
#[derive(Debug, Clone)]
struct VaultAccess {
    policy: Arc<mb_core::Access>,
    source: Option<FileStamp>,
}

/// Cheap evidence that a file has not changed. Size alone is far too weak for an ACL, so
/// the modification time carries it; a rewrite that preserves both is a same-content save.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
}

const MAX_CLIPS_PER_MINUTE: u32 = 12;
const MAX_SHARE_REQUESTS_PER_TOKEN_PER_MINUTE: u32 = 60;
const MAX_SHARE_REQUESTS_PER_IP_PER_MINUTE: u32 = 600;

#[derive(Debug, Clone, Copy)]
struct PeerIp(Option<IpAddr>);

impl<S> FromRequestParts<S> for PeerIp
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|info| info.0.ip()),
        ))
    }
}

#[derive(Debug, Clone, Copy)]
struct ClipBudget {
    window: std::time::Instant,
    used: u32,
}

impl ClipBudget {
    fn new() -> Self {
        Self {
            window: std::time::Instant::now(),
            used: 0,
        }
    }

    fn allow(&mut self) -> bool {
        let now = std::time::Instant::now();
        if now.duration_since(self.window) >= std::time::Duration::from_secs(60) {
            self.window = now;
            self.used = 0;
        }
        self.used = self.used.saturating_add(1);
        self.used <= MAX_CLIPS_PER_MINUTE
    }
}

impl FileStamp {
    fn of(path: &std::path::Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

pub mod desktop;
mod desktop_connect;
mod desktop_disconnect;
mod desktop_forward;
mod desktop_sync;
mod devices;
mod folder_ui;
mod mcp;
mod mcp_settings;
mod oidc;
mod onboarding;
mod replica_local;
#[cfg(target_os = "linux")]
mod shallow_directory;
mod vault_discovery;
#[cfg(target_os = "linux")]
mod vault_registration;

fn project_registration_routes() -> Router<Arc<AppState>> {
    #[cfg(target_os = "linux")]
    {
        Router::new()
            .route(
                "/api/v1/vault-locations/{id}/preview",
                post(vault_registration::preview),
            )
            .route(
                "/api/v1/vault-locations/{id}/register",
                post(vault_registration::register),
            )
            .route(
                "/api/v1/vault-locations/{id}/directories",
                post(vault_registration::create_directory),
            )
            .route(
                "/api/v1/vaults/{slug}/directory",
                get(shallow_directory::directory),
            )
    }
    #[cfg(not(target_os = "linux"))]
    {
        Router::new()
    }
}

impl AppState {
    fn allow_clip(&self, vault: &Slug, actor: &Username) -> bool {
        self.clip_budgets.lock().is_ok_and(|mut budgets| {
            budgets
                .entry((vault.clone(), actor.clone()))
                .or_insert_with(ClipBudget::new)
                .allow()
        })
    }

    fn staged_media(&self, vault: &Slug, actor: &Username, path: &str) -> bool {
        self.media_uploads.lock().is_ok_and(|mut uploads| {
            let now = std::time::Instant::now();
            uploads.retain(|_, expires| *expires > now);
            uploads.contains_key(&(vault.clone(), actor.clone(), path.to_string()))
        })
    }

    fn active_media_grants(&self, vault: &Slug) -> Vec<String> {
        self.media_uploads.lock().map_or_else(
            |_| Vec::new(),
            |mut uploads| {
                let now = std::time::Instant::now();
                uploads.retain(|(slug, _, _), expires| slug != vault || *expires > now);
                uploads
                    .keys()
                    .filter(|(slug, _, _)| slug == vault)
                    .map(|(_, _, path)| path.clone())
                    .collect()
            },
        )
    }

    /// Runs one maintenance tick. Blocking: callers must keep it off the async runtime.
    ///
    /// Policy is refreshed before documents are, so a broadcast in this tick is filtered by
    /// the ACL as it stands now rather than as it stood when the tick began.
    pub fn maintain_sync(&self, changed: &Changes) -> Vec<String> {
        self.maintain_sync_with_flushed(changed).0
    }

    /// Runs sync maintenance and reports Markdown files newly available to the index.
    pub fn maintain_sync_with_flushed(&self, changed: &Changes) -> (Vec<String>, Vec<PathBuf>) {
        let mut errors = self.reload_access();
        let (sync_errors, flushed) = self.security.sync.maintain_with_flushed(
            std::time::Instant::now(),
            changed,
            &|slug, note, user| self.may_read_note(slug, note, user),
        );
        errors.extend(sync_errors);
        (errors, flushed)
    }

    /// Brings every vault's index in step with its files (§9.1).
    ///
    /// Separate from [`AppState::maintain_sync`] and on its own cadence: sync maintenance
    /// inspects the notes that are *open*, while a full index reconcile walks the whole
    /// vault, and doing that at sync cadence would spend a directory walk of 10 000 notes
    /// every few hundred milliseconds to notice nothing. `indexing.rs` has the two cadences.
    ///
    /// Blocking: callers must keep it off the async runtime.
    pub fn maintain_index(&self, changed: &Changes) -> Vec<String> {
        let vaults = self.vault_snapshot();
        // why: directory creation/removal schedules All, so new eligible descendants get
        // native subscriptions before indexing without rescanning on every file edit.
        let mut errors = if matches!(changed, Changes::All) {
            self.watchers.refresh_filtered()
        } else {
            Vec::new()
        };
        errors.extend(
            self.indexes
                .maintain(vaults.iter().map(Arc::as_ref), changed),
        );
        for vault in &vaults {
            let now = std::time::SystemTime::now();
            match vault.notes() {
                Ok(notes) => {
                    for note in notes {
                        if let Err(error) =
                            crate::history::HistoryStore::new(vault.root(), &note).prune(now)
                        {
                            errors.push(format!("vault `{}` history: {error}", vault.slug()));
                        }
                    }
                }
                Err(error) => errors.push(format!("vault `{}` history: {error}", vault.slug())),
            }
            if let Err(error) = TrashStore::new(vault).purge_expired(crate::audit::unix_seconds()) {
                errors.push(format!("vault `{}` trash: {error}", vault.slug()));
            }
            let Some(access) = self.access_for(vault.slug()) else {
                errors.push(format!(
                    "vault `{}`: no live policy is available; ACL zones were not updated",
                    vault.slug()
                ));
                continue;
            };
            if let Err(error) = self.indexes.maintain_zones(vault, &access) {
                errors.push(error);
            }
        }
        errors
    }

    /// Materializes every configured remote media backend into its vault.
    pub async fn materialize_media(&self) -> Vec<String> {
        let mut errors = Vec::new();
        for vault in &self.vault_snapshot() {
            if matches!(vault.media_backend(), crate::MediaBackendConfig::Local) {
                continue;
            }
            if let Err(error) = crate::media::materialize(vault).await {
                errors.push(format!("vault `{}`: {error}", vault.slug()));
            }
        }
        errors
    }

    /// Removes abandoned uploads after their temporary authorization has expired.
    pub async fn prune_media(&self) -> Vec<String> {
        let mut errors = Vec::new();
        for vault in self.vault_snapshot() {
            let protected = self.active_media_grants(vault.slug());
            if let Err(error) = crate::media::prune_orphaned(&vault, &protected).await {
                errors.push(format!("vault `{}`: {error}", vault.slug()));
            }
        }
        errors
    }

    /// Every directory whose contents this server must notice changing.
    #[must_use]
    pub fn watch_roots(&self) -> Vec<PathBuf> {
        let mut roots: Vec<_> = self
            .vault_snapshot()
            .iter()
            .map(|vault| vault.root().to_path_buf())
            .collect();
        if let Some(management) = &self.management {
            roots.push(management.root.clone());
        }
        roots
    }

    /// Starts the server-owned watcher lifecycle, including later external enrollments.
    /// Blocking: invoke outside the async executor. Dropping the lease stops all watchers.
    pub fn start_watching(
        &self,
        signal: Arc<WatchSignal>,
    ) -> Result<(crate::watch::WatchLease, Vec<String>), Error> {
        let filtered: Vec<_> = self
            .vault_snapshot()
            .iter()
            .filter(|vault| vault.ignore_non_writable_folders())
            .map(|vault| vault.root().to_path_buf())
            .collect();
        self.watchers
            .start(&self.watch_roots(), &filtered, signal)
            .map_err(Error::Config)
    }

    /// The E3 re-check every outbound sync frame passes through, per recipient.
    ///
    /// Fails closed on an unparseable slug, an unregistered vault, a missing ACL or an
    /// unparseable note — the same neutral denial [`SYNC_DENIED`] gives on the way in.
    fn may_read_note(&self, slug: &str, note: &str, user: &Username) -> bool {
        let Ok(slug) = Slug::parse(slug) else {
            return false;
        };
        let Some(access) = self.access_for(&slug) else {
            return false;
        };
        let Ok(path) = mb_core::NotePath::parse(note) else {
            return false;
        };
        let Some(vault) = self.vault(slug.as_str()) else {
            return false;
        };
        access.effective_role(user, &path) != mb_core::Role::None && vault.resolve(note).is_ok()
    }

    /// Builds the production state: authentication plus fail-closed ACLs for every vault.
    pub fn authenticated(vaults: Vec<Vault>, auth: mb_auth::AuthDb) -> Result<Self, Error> {
        Self::authenticated_with_audit(vaults, auth, None)
    }

    /// Adds a canonical Vite build root for the interactive editor surface.
    pub fn authenticated_with_web_root(
        vaults: Vec<Vault>,
        auth: mb_auth::AuthDb,
        web_root: PathBuf,
    ) -> Result<Self, Error> {
        let mut state = Self::authenticated(vaults, auth)?;
        state.web_root = web_root.canonicalize().ok();
        Ok(state)
    }

    /// Builds production state with audit logging and an interactive-editor asset root.
    pub fn authenticated_with_audit_and_web_root(
        vaults: Vec<Vault>,
        auth: mb_auth::AuthDb,
        audit: Option<AuditLog>,
        web_root: PathBuf,
    ) -> Result<Self, Error> {
        let mut state = Self::authenticated_with_audit(vaults, auth, audit)?;
        state.web_root = web_root.canonicalize().ok();
        Ok(state)
    }

    /// Points the server at its own data directory, for storage that is not a vault's (§4.1).
    #[must_use]
    pub fn with_data_dir(mut self, data_dir: PathBuf) -> Self {
        self.data_dir = Some(data_dir);
        self
    }

    /// Builds production state with authentication, ACLs, and an audit writer.
    pub fn authenticated_with_audit(
        vaults: Vec<Vault>,
        auth: mb_auth::AuthDb,
        audit: Option<AuditLog>,
    ) -> Result<Self, Error> {
        let mut registered = BTreeMap::new();
        let mut access = BTreeMap::new();
        for vault in vaults {
            let policy =
                AccessFile::load(vault.root()).map_err(|error| Error::Access(error.to_string()))?;
            access.insert(
                vault.slug().clone(),
                VaultAccess {
                    policy: Arc::new(policy.policy().clone()),
                    source: FileStamp::of(&vault.root().join("access.toml")),
                },
            );
            registered.insert(vault.slug().clone(), Arc::new(vault));
        }
        Ok(Self {
            vaults: RwLock::new(registered),
            management: None,
            #[cfg(target_os = "linux")]
            discovery: vault_discovery::DiscoveryGate::new(),
            #[cfg(target_os = "linux")]
            registration: vault_registration::RegistrationGate::new(),
            #[cfg(target_os = "linux")]
            directory: shallow_directory::DirectoryGate::new(),
            watchers: crate::watch::RuntimeWatchers::default(),
            web_root: None,
            data_dir: None,
            assets: RwLock::new(BTreeMap::new()),
            indexes: IndexRegistry::default(),
            media_manifest: Mutex::new(()),
            media_uploads: Mutex::new(HashMap::new()),
            clip_budgets: Mutex::new(HashMap::new()),
            share_budgets: Mutex::new(HashMap::new()),
            share_ip_budgets: Mutex::new(HashMap::new()),
            device_budgets: Mutex::new(HashMap::new()),
            user_groups: RwLock::new(parse_groups(auth.all_groups().unwrap_or_default())),
            security: Security {
                auth: Mutex::new(auth),
                access: RwLock::new(access),
                audit,
                sync: SyncRegistry::default(),
                titles: RwLock::new(BTreeMap::new()),
            },
            desktop: None,
            oidc: None,
            mcp: None,
        })
    }

    /// Puts this server behind the desktop app's guard (E34): only the window holding the
    /// launch code is admitted, and it is signed in as the local user.
    #[must_use]
    pub fn with_desktop(mut self, access: desktop::DesktopAccess) -> Self {
        self.desktop = Some(access);
        self
    }

    /// This vault's title cache, created on first use.
    fn title_cache(&self, slug: &Slug) -> Arc<TitleCache> {
        if let Ok(caches) = self.security.titles.read()
            && let Some(cache) = caches.get(slug)
        {
            return Arc::clone(cache);
        }
        let Ok(mut caches) = self.security.titles.write() else {
            // A poisoned lock costs the cache, not the request: an uncached instance still
            // returns correct titles, just slowly.
            return Arc::new(TitleCache::new());
        };
        Arc::clone(
            caches
                .entry(slug.clone())
                .or_insert_with(|| Arc::new(TitleCache::new())),
        )
    }

    /// This asset's gzipped bytes, compressing and caching them on first use.
    ///
    /// `None` means "serve it uncompressed" — a read failure, a compression failure or a
    /// poisoned lock all cost the compression, never the response. `path` must already be
    /// the canonicalized, containment-checked path: this is a cache, not a boundary.
    fn compressed_asset(&self, path: &std::path::Path) -> Option<axum::body::Bytes> {
        let stamp = FileStamp::of(path)?;
        if let Ok(cache) = self.assets.read()
            && let Some(hit) = cache.get(path)
            && hit.stamp == stamp
        {
            return Some(hit.gzip.clone());
        }
        let bytes = std::fs::read(path).ok()?;
        let gzip = axum::body::Bytes::from(crate::compress::to_gzip(&bytes).ok()?);
        // Never larger than the file: a bundle asset that does not compress is served as it
        // is rather than grown by an envelope.
        if gzip.len() >= bytes.len() {
            return None;
        }
        if let Ok(mut cache) = self.assets.write() {
            cache.insert(
                path.to_path_buf(),
                CachedAsset {
                    stamp,
                    gzip: gzip.clone(),
                },
            );
        }
        Some(gzip)
    }

    /// Returns a shared vault handle without holding the registry lock during a request.
    #[must_use]
    pub fn vault(&self, slug: &str) -> Option<Arc<Vault>> {
        // Parsing first means an unparseable slug can never be used as a map key or reach
        // the filesystem, whatever it contains.
        let slug = Slug::parse(slug).ok()?;
        self.vaults.read().ok()?.get(&slug).cloned()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.vaults.read().map(|vaults| vaults.len()).unwrap_or(0)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn vault_snapshot(&self) -> Vec<Arc<Vault>> {
        self.vaults
            .read()
            .map(|vaults| vaults.values().cloned().collect())
            .unwrap_or_default()
    }
}

/// Builds the router.
pub fn router(state: Arc<AppState>) -> Router {
    let guarded = state.desktop.is_some().then(|| Arc::clone(&state));
    let desktop_routes = if guarded.is_some() {
        Router::new()
            .route(
                "/desktop/connect",
                get(desktop_connect::page_handler)
                    .post(desktop_connect::start)
                    .layer(DefaultBodyLimit::max(8 * 1024)),
            )
            .route("/desktop/connect/cancel", post(desktop_connect::cancel))
            .route("/desktop/connect/open", post(desktop_connect::open))
            .route(
                "/api/v1/vaults/{slug}/offline",
                get(desktop_sync::offline_get)
                    .post(desktop_sync::offline_set)
                    .layer(DefaultBodyLimit::max(8 * 1024)),
            )
            .route(
                "/api/v1/vaults/{slug}/offline/retry",
                post(desktop_sync::offline_retry).layer(DefaultBodyLimit::max(8 * 1024)),
            )
            .route(
                "/api/v1/vaults/{slug}/recovered",
                post(desktop_sync::recovered_place).layer(DefaultBodyLimit::max(8 * 1024)),
            )
            .route("/desktop/connect/new", get(desktop_connect::new_server))
            .route(
                "/desktop/disconnect",
                get(desktop_disconnect::dialog)
                    .post(desktop_disconnect::disconnect)
                    .layer(DefaultBodyLimit::max(8 * 1024)),
            )
    } else {
        Router::new()
    };
    let router = Router::new()
        .merge(desktop_routes)
        .merge(project_registration_routes())
        .route("/", get(index))
        .route("/settings/mcp", get(mcp_settings::page))
        .route("/settings/mcp.js", get(mcp_settings::script))
        .route(
            "/api/v1/settings/mcp",
            get(mcp_settings::load)
                .patch(mcp_settings::change)
                .layer(DefaultBodyLimit::max(8 * 1024)),
        )
        .route(
            "/api/v1/settings/mcp/tokens",
            post(mcp_settings::create).layer(DefaultBodyLimit::max(8 * 1024)),
        )
        .route(
            "/api/v1/settings/mcp/tokens/{id}",
            patch(mcp_settings::update_token)
                .delete(mcp_settings::revoke)
                .layer(DefaultBodyLimit::max(8 * 1024)),
        )
        .route("/login", post(login))
        .route(
            "/devices/authorize",
            get(devices::authorize_page)
                .post(devices::authorize)
                .layer(DefaultBodyLimit::max(8 * 1024)),
        )
        .route(
            "/api/v1/devices/token",
            post(devices::token).layer(DefaultBodyLimit::max(8 * 1024)),
        )
        .route(
            "/api/v1/devices/self",
            get(devices::whoami).delete(devices::revoke_self),
        )
        .route("/logout", get(logout))
        .route("/oidc/start", get(oidc::start))
        .route("/oidc/callback", get(oidc::callback))
        .route(
            "/setup",
            get(onboarding::setup_page)
                .post(onboarding::setup)
                .layer(DefaultBodyLimit::max(8 * 1024)),
        )
        .route(
            "/vaults/new",
            get(onboarding::new_vault_page)
                .post(onboarding::create_vault)
                .layer(DefaultBodyLimit::max(8 * 1024)),
        )
        .route("/vaults/add", get(folder_ui::page))
        .route("/api/v1/sync", get(websocket))
        .route("/api/v1/vaults", get(vault_index_json))
        .route("/api/v1/vault-locations", get(vault_discovery::locations))
        .route(
            "/api/v1/vault-locations/{id}/directories",
            get(vault_discovery::directories),
        )
        .route(
            "/api/v1/vault-locations/{id}/status",
            get(vault_discovery::status),
        )
        .route(
            "/api/v1/vaults/{slug}/folders",
            get(folder_index)
                .post(create_folder)
                .delete(delete_folder)
                .layer(DefaultBodyLimit::max(8 * 1024)),
        )
        .route(
            "/api/v1/vaults/{slug}/notes",
            get(note_index)
                .post(create_note)
                // A create body is one path. Bounded here for the same reason `rename`'s is.
                .layer(DefaultBodyLimit::max(8 * 1024)),
        )
        .route("/api/v1/vaults/{slug}/notes/{*note}", delete(delete_note))
        .route("/api/v1/vaults/{slug}/trash", get(trash_index))
        .route("/api/v1/vaults/{slug}/trash/{id}", post(restore_trash))
        .route(
            "/api/v1/vaults/{slug}/history/{*note}",
            get(note_history)
                .post(restore_note_history)
                .layer(DefaultBodyLimit::max(8 * 1024)),
        )
        .route(
            "/api/v1/vaults/{slug}/backlinks/{*note}",
            get(note_backlinks),
        )
        .route("/api/v1/vaults/{slug}/graph", get(vault_graph))
        .route("/api/v1/vaults/{slug}/graph/{*note}", get(note_graph))
        .route("/api/v1/vaults/{slug}/search", get(search_notes))
        .route("/api/v1/vaults/{slug}/templates", get(template_index))
        .route("/api/v1/vaults/{slug}/daily", get(daily_index))
        .route(
            "/api/v1/vaults/{slug}/templates/{*template}",
            get(template_content),
        )
        .route("/api/v1/vaults/{slug}/tasks", get(vault_tasks))
        .route(
            "/api/v1/vaults/{slug}/clip",
            post(clip_note).layer(DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route(
            "/api/v1/vaults/{slug}/shares",
            get(share_links)
                .post(create_share_link)
                .layer(DefaultBodyLimit::max(8 * 1024)),
        )
        .route(
            "/api/v1/vaults/{slug}/shares/{id}",
            delete(revoke_share_link),
        )
        .route("/api/v1/vaults/{slug}/emoji", get(vault_emoji))
        .route(
            "/api/v1/vaults/{slug}/emoji/packs/{pack}",
            put(vault_emoji_upload)
                .delete(vault_emoji_delete)
                .layer(DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route("/api/v1/vaults/{slug}/emoji/packs", get(vault_emoji_packs))
        .route(
            "/api/v1/vaults/{slug}/settings",
            get(vault_settings_load)
                .put(vault_settings_save)
                .layer(DefaultBodyLimit::max(8 * 1024)),
        )
        // why: a separate prefix rather than `emoji/entries/…`, which the `emoji/{*asset}`
        // image route below would otherwise share with a pack legitimately named `entries`.
        .route(
            "/api/v1/vaults/{slug}/emoji-entries/{shortcode}",
            delete(vault_emoji_entry_delete),
        )
        .route(
            "/api/v1/vaults/{slug}/emoji-entries/{shortcode}/aliases/{alias}",
            delete(vault_emoji_alias_delete),
        )
        .route(
            "/api/v1/vaults/{slug}/emoji/{*asset}",
            get(vault_emoji_asset),
        )
        .route(
            "/api/v1/emoji/packs/{pack}",
            put(shared_emoji_upload)
                .delete(shared_emoji_delete)
                .layer(DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route(
            "/api/v1/vaults/{slug}/media",
            post(media_upload).layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route("/api/v1/vaults/{slug}/media/{*media}", get(media))
        .route(
            "/api/v1/vaults/{slug}/drawings/{*drawing}",
            get(drawing)
                .put(drawing_save)
                .layer(DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .route(
            "/api/v1/vaults/{slug}/drawing-exports/{*drawing}",
            put(drawing_exports).layer(DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route(
            "/api/v1/vaults/{slug}/search/segments",
            get(search_segments),
        )
        .route(
            "/api/v1/vaults/{slug}/search/segments/{zone_id}",
            get(search_segment),
        )
        .route("/api/v1/vaults/{slug}/tags", get(tag_index))
        .route("/api/v1/vaults/{slug}/tags/{*prefix}", get(tagged_notes))
        .route(
            "/api/v1/vaults/{slug}/rename",
            post(rename)
                // A rename body is two names. Bounded before the handler so an
                // authenticated member cannot make the server buffer a megabyte of them.
                .layer(DefaultBodyLimit::max(8 * 1024)),
        )
        .route("/api/v1/vaults/{slug}/embed/{*target}", get(note_embed))
        .route("/api/v1/vaults/{slug}/resolve/{*target}", get(note_resolve))
        .route(
            "/api/v1/vaults/{slug}/bookmarks",
            get(bookmarks_load)
                .put(bookmarks_save)
                .layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/v1/vaults/{slug}/workspace/{device}",
            get(workspace_load)
                .put(workspace_save)
                // why: bounded before the handler sees it. `WorkspaceStore::save` also
                // refuses an oversized layout, but axum's 2 MB default would buffer the
                // whole thing first — an authenticated member gets to allocate that per
                // request otherwise.
                .layer(DefaultBodyLimit::max(crate::workspace::MAX_LAYOUT_BYTES)),
        )
        .route("/assets/{*asset}", get(asset))
        // The three files a service worker needs at the root of the origin (§7.4). They are
        // named individually rather than served from a directory: a wildcard over the build
        // root would hand out whatever else an operator keeps beside their bundle, and the
        // whole point of `asset`'s containment check is that it must not.
        .route("/app.html", get(app_shell))
        .route("/sw.js", get(service_worker))
        .route("/manifest.webmanifest", get(web_manifest))
        .route("/icon.svg", get(app_icon))
        .route("/share", get(app_shell))
        .route("/s/media/{media_scope}/{*media}", get(public_share_media))
        .route("/s/{token}", get(public_share).post(public_share_post))
        .route("/v/{slug}", get(vault_index))
        .route(
            "/v/{slug}/new",
            post(create_note_from_form).layer(DefaultBodyLimit::max(8 * 1024)),
        )
        .route("/v/{slug}/", get(vault_index))
        .route("/v/{slug}/media/{*media}", get(media))
        .route("/v/{slug}/{*note}", get(note))
        .fallback(not_found)
        .with_state(state)
        // Outermost, so it sees every response including the fallback's. §21.2 budgets the
        // critical path in gzip and this is what makes the wire agree with the budget;
        // `compress.rs` documents what it will and will not touch, and why the WebSocket
        // upgrade passes through it untouched.
        .layer(axum::middleware::from_fn(crate::compress::gzip));
    // why: outside compression and routing, so a refused request reaches no handler, no
    // fallback and no asset read. Only the desktop app's state carries a guard.
    match guarded {
        // E37's forwarding sits inside the guard: only the admitted window reaches it.
        Some(state) => router
            .layer(axum::middleware::from_fn_with_state(
                Arc::clone(&state),
                desktop_forward::forward,
            ))
            .layer(axum::middleware::from_fn_with_state(state, desktop::guard)),
        None => router,
    }
}

/// The largest sync frame the server will read.
///
/// why: awareness carries opaque client JSON that is rebroadcast to a whole room. Without a
/// ceiling, one client turns a 10 MB presence payload into 10 MB per room member.
const MAX_SYNC_FRAME_BYTES: usize = 512 * 1024;

/// Frames one connection may send per second before the server stops reading it.
const MAX_SYNC_FRAMES_PER_SECOND: u32 = 240;

/// How a sync connection proves who it is.
///
/// why: a session cookie names a user for the whole server, but an API token is scoped to
/// one vault and can be revoked mid-connection. Keeping the credential rather than the
/// resolved identity means the token is re-checked on every frame, so revoking it takes
/// effect on the next frame instead of when the socket happens to close.
#[derive(Debug)]
enum WebsocketAuth {
    Session(Username),
    ApiToken(mb_auth::ApiToken),
    /// A desktop replica (§6.8.1, §7.6.9), acting as its user in every vault that user reads.
    Device(mb_auth::DeviceToken),
}

async fn websocket(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    websocket: WebSocketUpgrade,
) -> Response {
    // Only lexical validity is checked here. Whether a token still authorizes anything is a
    // per-frame question, because the answer changes while the socket is open.
    let auth = match state.authenticated_user(&headers) {
        Some(user) => WebsocketAuth::Session(user),
        None => {
            let bearer = bearer_token(&headers);
            if let Some(token) = bearer.and_then(mb_auth::DeviceToken::from_secret) {
                WebsocketAuth::Device(token)
            } else if let Some(token) = bearer.and_then(mb_auth::ApiToken::from_secret) {
                WebsocketAuth::ApiToken(token)
            } else {
                return StatusCode::UNAUTHORIZED.into_response();
            }
        }
    };
    websocket
        .max_message_size(MAX_SYNC_FRAME_BYTES)
        .on_upgrade(move |socket| sync_socket(socket, state, auth))
        .into_response()
}

async fn sync_socket(socket: WebSocket, state: Arc<AppState>, auth: WebsocketAuth) {
    let connection = ConnectionId::issue();
    let auth = Arc::new(auth);
    let (mut writer, mut reader) = socket.split();
    let (outbound, mut incoming) = tokio::sync::mpsc::unbounded_channel::<ServerFrame>();
    let write_task = tokio::spawn(async move {
        while let Some(frame) = incoming.recv().await {
            if matches!(frame, ServerFrame::Close) {
                drop(writer.send(Message::Close(None)).await);
                break;
            }
            let Some(encoded) = frame.to_wire() else {
                continue;
            };
            let message = match encoded {
                Wire::Text(text) => Message::Text(text.into()),
                Wire::Binary(bytes) => Message::Binary(bytes.into()),
            };
            if writer.send(message).await.is_err() {
                break;
            }
        }
    });
    let mut budget = FrameBudget::new();
    // A desktop app's server vaults are relayed upstream while online (§7.6.10, E37).
    let mut relays = desktop_forward::Relays::default();
    while let Some(Ok(message)) = reader.next().await {
        let parsed = match &message {
            Message::Text(text) => serde_json::from_str::<ClientFrame>(text).ok(),
            Message::Binary(bytes) => ClientFrame::from_binary(bytes),
            _ => continue,
        };
        drop(message);
        if !budget.allow() {
            drop(outbound.send(ServerFrame::Error {
                code: "rate_limited",
            }));
            break;
        }
        let Some(frame) = parsed else {
            drop(outbound.send(ServerFrame::Error {
                code: "malformed_frame",
            }));
            continue;
        };
        if state.desktop.is_some() && relays.relay(&state, &frame, &outbound).await {
            continue;
        }
        // why: every sync frame touches the filesystem — opening a sidecar, appending an
        // update, materializing Markdown — under a registry-wide lock. Run inline, one slow
        // note stalls the whole runtime. Awaited one at a time so a connection's updates
        // still apply in the order it sent them.
        let worker = (Arc::clone(&state), Arc::clone(&auth), outbound.clone());
        let response = tokio::task::spawn_blocking(move || {
            let (state, auth, outbound) = worker;
            handle_sync_frame(&state, &auth, connection, frame, outbound)
        })
        .await;
        match response {
            Ok(Some(frame)) => drop(outbound.send(frame)),
            Ok(None) => {}
            Err(_) => break,
        }
    }
    let leaving = Arc::clone(&state);
    let closed = tokio::task::spawn_blocking(move || leaving.security.sync.disconnect(connection));
    for error in closed.await.unwrap_or_default() {
        eprintln!("memberberry sync disconnect: {error}");
    }
    write_task.abort();
}

/// A fixed-window frame allowance for one connection.
#[derive(Debug)]
struct FrameBudget {
    window: std::time::Instant,
    used: u32,
}

impl FrameBudget {
    fn new() -> Self {
        Self {
            window: std::time::Instant::now(),
            used: 0,
        }
    }

    fn allow(&mut self) -> bool {
        let now = std::time::Instant::now();
        if now.duration_since(self.window) >= std::time::Duration::from_secs(1) {
            self.window = now;
            self.used = 0;
        }
        self.used += 1;
        self.used <= MAX_SYNC_FRAMES_PER_SECOND
    }
}

/// The one reply every sync-frame denial collapses to.
///
/// why: an unknown vault, an unresolvable path, a missing ACL and a denied role must be
/// indistinguishable. Silence is distinguishable too — an earlier revision returned no
/// frame for a path that did not resolve and `not_found` for one the caller merely could
/// not read, which let a non-member enumerate a vault's notes (§3.2).
const SYNC_DENIED: ServerFrame = ServerFrame::Error { code: "not_found" };

fn handle_sync_frame(
    state: &AppState,
    auth: &WebsocketAuth,
    connection: ConnectionId,
    frame: ClientFrame,
    outbound: tokio::sync::mpsc::UnboundedSender<ServerFrame>,
) -> Option<ServerFrame> {
    match frame {
        ClientFrame::Subscribe {
            vault,
            note,
            schema_version,
        } => {
            let Some(user) = state.websocket_user(auth, &vault) else {
                return Some(SYNC_DENIED);
            };
            let (vault, canonical, _) = match state.sync_target(&user, &vault, &note) {
                Ok(target) => target,
                Err(denial) => return Some(denial),
            };
            state
                .security
                .sync
                .subscribe_versioned(
                    &vault,
                    &canonical,
                    crate::sync::SchemaSubscription {
                        note: &note,
                        user: &user,
                        connection,
                        outbound,
                        schema_version: schema_version.as_u64(),
                    },
                    &|slug, note, reader| state.may_read_note(slug, note, reader),
                )
                .err()
                .map(|_| ServerFrame::Error {
                    code: "schema_refresh_required",
                })
        }
        ClientFrame::Update {
            vault,
            note,
            update,
        } => {
            let Some(user) = state.websocket_user(auth, &vault) else {
                return Some(SYNC_DENIED);
            };
            let (vault, canonical, role) = match state.sync_target(&user, &vault, &note) {
                Ok(target) => target,
                Err(denial) => return Some(denial),
            };
            if state
                .security
                .sync
                .require_admitted(&vault, &canonical, connection)
                .is_err()
            {
                return Some(ServerFrame::Error {
                    code: "schema_refresh_required",
                });
            }
            if !matches!(role, mb_core::Role::Owner | mb_core::Role::Editor) {
                return Some(ServerFrame::Error { code: "read_only" });
            }
            state
                .security
                .sync
                .apply_update_as(
                    &vault,
                    &canonical,
                    &update,
                    user.as_str(),
                    &|slug, note, reader| state.may_read_note(slug, note, reader),
                )
                .err()
                .map(|_| ServerFrame::Error {
                    code: "invalid_update",
                })
        }
        ClientFrame::Unsubscribe { vault, note } => {
            let Some(user) = state.websocket_user(auth, &vault) else {
                return Some(SYNC_DENIED);
            };
            let (vault, canonical, _) = match state.sync_target(&user, &vault, &note) {
                Ok(target) => target,
                Err(denial) => return Some(denial),
            };
            state
                .security
                .sync
                .unsubscribe(&vault, &canonical, connection)
                .err()
                .map(|_| SYNC_DENIED)
        }
        ClientFrame::Awareness {
            vault,
            note,
            clients,
            state: awareness,
        } => {
            let Some(user) = state.websocket_user(auth, &vault) else {
                return Some(SYNC_DENIED);
            };
            let (vault, canonical, _) = match state.sync_target(&user, &vault, &note) {
                Ok(target) => target,
                Err(denial) => return Some(denial),
            };
            if state
                .security
                .sync
                .require_admitted(&vault, &canonical, connection)
                .is_err()
            {
                return Some(ServerFrame::Error {
                    code: "schema_refresh_required",
                });
            }
            state.security.sync.broadcast_awareness(
                &vault,
                &canonical,
                Announcement {
                    user: user.as_str(),
                    connection,
                    clients: &clients,
                    state: awareness,
                },
                &|slug, note, reader| state.may_read_note(slug, note, reader),
            );
            None
        }
    }
}

async fn index(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if onboarding::needs_setup(&state) {
        return axum::response::Redirect::to("/setup").into_response();
    }
    if state.authenticated_user(&headers).is_none() {
        return login_page(&state.sign_in_options()).into_response();
    }
    let picker = vaults_home(&state, &headers);
    let page = page_with(picker_policy(&state), "Your vaults", &picker.body);
    // why: a `Refresh` header rather than script, which the picker's CSP forbids — the same
    // way the connect page waits (§7.6.11). Only here: a picker under a dialog must not
    // reload and throw the dialog away.
    if picker.waiting {
        ([(header::REFRESH, "3")], page).into_response()
    } else {
        page.into_response()
    }
}

/// The picker may submit forms only where it carries them: in the desktop app (§7.6.11).
///
/// why: in a browser the picker has no form at all, so it keeps `form-action 'none'` —
/// a policy is widened only for a page whose job needs it.
fn picker_policy(state: &AppState) -> PagePolicy {
    if state.desktop.is_some() {
        PagePolicy::Picker
    } else {
        PagePolicy::Content
    }
}

/// The vault picker with `dialog` over it, the rest of the page inert behind it.
///
/// why: these pages run no script (their CSP forbids it), so a confirmation cannot be a
/// script-driven modal. The picker is rendered underneath instead, so the dialog reads as
/// one over the page the user was on, and its Cancel is a link back to that page.
pub(super) fn vaults_home_with_dialog(
    state: &AppState,
    headers: &HeaderMap,
    status: StatusCode,
    title: &str,
    dialog: &str,
) -> Response {
    let mut body = String::from("<div class=\"mb-under\" inert>");
    body.push_str(&vaults_home(state, headers).body);
    body.push_str("</div>");
    body.push_str(dialog);
    (status, page_with(picker_policy(state), title, &body)).into_response()
}

/// The vault picker's body, and whether a server's vaults are still on their way.
struct Picker {
    body: String,
    /// A signed-in server's vault list has not been read yet: the page should reload.
    waiting: bool,
}

/// The vault picker's body: a card per vault the reader can open, grouped by where it
/// lives — on this device, or on each known server (§7.6.10, §7.6.11). In a browser there
/// is one group and no heading.
fn vaults_home(state: &AppState, headers: &HeaderMap) -> Picker {
    let mut local_cards = String::new();
    let mut server_cards: BTreeMap<String, String> = BTreeMap::new();
    let mut visible = 0;
    for vault in &state.vault_snapshot() {
        let Some(access) = state.access_for(vault.slug()) else {
            continue;
        };
        let Some(view) = state.authorized_vault(vault, &access, headers) else {
            continue;
        };
        if !view.has_any_access().unwrap_or(false) {
            continue;
        }
        visible += 1;
        let server = state.server_vault_summary(vault.slug().as_str());
        // why: counted through the authorized view, so a vault never says how many notes
        // exist that this reader cannot see (§6.5).
        let readable = view.notes().map_or(0, |notes| notes.len());
        let (meta, warning) = match &server {
            Some(summary) => (summary.describe(), summary.unsent_line()),
            None => (count_notes(readable), None),
        };
        let out = match state.server_vault(vault.slug().as_str()) {
            Some(config) => server_cards.entry(config.origin).or_default(),
            None => &mut local_cards,
        };
        push_vault_card(out, vault, &meta, warning.as_deref());
    }
    let desktop = state.desktop.is_some();
    let mut body = String::from(
        "<div class=\"mb-vaults-head\"><p>Open a vault and pick up where you left off.</p><div class=\"mb-actions\">",
    );
    if state.is_server_admin(headers) {
        body.push_str(
            "<a class=\"mb-button mb-quiet mb-action\" href=\"/settings/mcp\">Settings</a>",
        );
        body.push_str("<a class=\"mb-button mb-action\" href=\"/vaults/new\">New vault</a>");
    }
    // why: in the desktop app there is no one to log out — its guard signs the window
    // straight back in (§7.6.8) — so the button that did nothing becomes the way to a server.
    if desktop {
        body.push_str(
            "<a class=\"mb-button mb-quiet mb-action\" href=\"/desktop/connect/new\">Connect a server</a>",
        );
    } else {
        body.push_str("<a class=\"mb-button mb-quiet mb-action\" href=\"/logout\">Log out</a>");
    }
    body.push_str("</div></div>");
    let mut waiting = false;
    if desktop {
        let groups = state.server_groups();
        for group in &groups {
            body.push_str(&group.head);
            let cards = server_cards.get(&group.origin).map_or("", String::as_str);
            waiting |= group.contents.awaits_reload(!cards.is_empty());
            push_vault_grid(&mut body, cards, group.contents.empty_line());
            body.push_str("</section>");
        }
        body.push_str(
            "<section class=\"mb-vault-group\" data-local=\"true\"><div class=\"mb-group-head\">",
        );
        body.push_str(DEVICE_MARK);
        body.push_str(
            "<div class=\"mb-group-id\"><h2 class=\"mb-group-title\">On this device</h2>\
             <p class=\"mb-group-sub\">Plain Markdown in your Memberberry folder</p></div></div>",
        );
        push_vault_grid(
            &mut body,
            &local_cards,
            "Vaults you create here live in your Memberberry folder.",
        );
        body.push_str("</section>");
        body.push_str("<a class=\"mb-vault-connect\" href=\"/desktop/connect/new\"><strong>");
        body.push_str(if groups.is_empty() {
            "Connect your server"
        } else {
            "Connect another server"
        });
        body.push_str(
            "</strong><span>Work on a server's vaults here, online or with notes kept offline.</span></a>",
        );
    } else if visible == 0 {
        body.push_str(if state.is_server_admin(headers) {
            "<p class=\"mb-empty\">Create your first vault to get started.</p>"
        } else {
            "<p class=\"mb-empty\">No vaults are shared with you yet. Ask your administrator for an invitation.</p>"
        });
    } else {
        push_vault_grid(&mut body, &local_cards, "");
    }
    Picker { body, waiting }
}

/// This computer, drawn, for the picker's "On this device" heading.
const DEVICE_MARK: &str = "<span class=\"mb-group-mark\" aria-hidden=\"true\"><svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.6\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><rect x=\"4\" y=\"4\" width=\"16\" height=\"11\" rx=\"2\" /><path d=\"M2 19h20\" /></svg></span>";

/// "3 notes", "1 note", "No notes yet".
fn count_notes(count: usize) -> String {
    match count {
        0 => "No notes yet".to_string(),
        1 => "1 note".to_string(),
        n => format!("{n} notes"),
    }
}

fn push_vault_card(out: &mut String, vault: &Vault, meta: &str, warning: Option<&str>) {
    out.push_str("<li><a class=\"mb-vault-card\" href=\"/v/");
    push_escaped_attr(out, vault.slug().as_str());
    out.push('"');
    if let Some(accent) = vault.accent() {
        // A vault's own accent (§20.4), already validated as `#rrggbb`.
        out.push_str(" style=\"--accent-primary:");
        push_escaped_attr(out, accent.as_str());
        out.push('"');
    }
    out.push_str("><span class=\"mb-vault-mono\" aria-hidden=\"true\">");
    let initial: String = vault
        .name()
        .chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_default();
    push_escaped_text(out, &initial);
    out.push_str("</span><span class=\"mb-vault-text\"><span class=\"mb-vault-name\">");
    push_escaped_text(out, vault.name());
    out.push_str("</span><span class=\"mb-vault-meta\">");
    push_escaped_text(out, meta);
    out.push_str("</span>");
    if let Some(warning) = warning {
        out.push_str("<span class=\"mb-vault-warn\">");
        push_escaped_text(out, warning);
        out.push_str("</span>");
    }
    out.push_str("</span></a></li>");
}

fn push_vault_grid(out: &mut String, cards: &str, empty: &str) {
    if cards.is_empty() {
        if !empty.is_empty() {
            out.push_str("<p class=\"mb-empty\">");
            push_escaped_text(out, empty);
            out.push_str("</p>");
        }
        return;
    }
    out.push_str("<ul class=\"mb-vault-grid\">");
    out.push_str(cards);
    out.push_str("</ul>");
}

async fn vault_index(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    vault_index_page(&state, &slug, &headers, None)
}

/// Renders the vault index, optionally reporting why a create just failed.
///
/// Shared by the listing and by the create form's own error path, so a refusal comes back on
/// the page that asked rather than as a bare error document with no way onward.
fn vault_index_page(
    state: &AppState,
    slug: &str,
    headers: &HeaderMap,
    error: Option<&str>,
) -> Response {
    let Some(vault) = state.vault(slug) else {
        return not_found_page();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return not_found_page();
    };
    let Some(view) = state.authorized_vault(&vault, &access, headers) else {
        return not_found_page();
    };
    if !view.has_any_access().unwrap_or(false) {
        return not_found_page();
    }
    let notes = match view.notes() {
        Ok(notes) => notes,
        Err(error) => {
            eprintln!("memberberry vault access: {error}");
            return (StatusCode::SERVICE_UNAVAILABLE, page("Vault temporarily unavailable",
                "<p class=\"mb-empty\">This vault's folder cannot be read. Check that the folder still exists and that the server has permission to read it.</p><p class=\"mb-empty\">Check the server's filesystem permissions. On macOS, allow the app that starts Memberberry to access Documents in System Settings → Privacy &amp; Security → Files and Folders, then restart the server.</p><a class=\"mb-button mb-action\" href=\"/\">Back to your vaults</a>"
            )).into_response();
        }
    };

    if error.is_none()
        && let Some(response) = workspace_page(state, &vault, headers, "")
    {
        return response;
    }
    let mut body = String::new();
    body.push_str(
        "<div class=\"mb-library-toolbar\"><div><h2>All notes</h2><p class=\"mb-count\">",
    );
    body.push_str(&notes.len().to_string());
    body.push_str(if notes.len() == 1 { " note" } else { " notes" });
    body.push_str("</p></div><details class=\"mb-create\"");
    if notes.is_empty() || error.is_some() {
        body.push_str(" open");
    }
    body.push_str("> <summary class=\"mb-button\">New note</summary>");

    // why: the form is on this page rather than only in the workspace, and that is the whole
    // point of it. The editor is served from a note URL, so a vault with no notes has no way
    // to load the shell and therefore no way to reach the palette's create command. Without
    // something here, a freshly registered vault is a dead end that can only be escaped by
    // writing a Markdown file by hand.
    // The sign-in page's form vocabulary, not a second one: same classes, same tokens, so
    // this inherits the touch-target and focus-ring rules already proved on that page.
    body.push_str("<form class=\"mb-form\" method=\"post\" action=\"/v/");
    push_escaped_attr(&mut body, vault.slug().as_str());
    body.push_str("/new\">");
    if let Some(message) = error {
        // role="alert" so the refusal is heard as well as seen (AGENTS.md §4.4).
        body.push_str("<p class=\"mb-form-error\" role=\"alert\">");
        push_escaped_text(&mut body, message);
        body.push_str("</p>");
    }
    body.push_str(
        "<div class=\"mb-field\"><label for=\"mb-new-note\">New note</label>\
         <input id=\"mb-new-note\" name=\"name\" autocomplete=\"off\" spellcheck=\"false\" \
         required ",
    );
    // Autofocus only when the vault is empty: that is the one visit where creating a note is
    // certainly what the reader came to do, and stealing focus from the list otherwise would
    // fight anyone who arrived to open something.
    if notes.is_empty() {
        body.push_str("autofocus ");
    }
    body.push_str("/></div>");
    body.push_str("<button class=\"mb-button\" type=\"submit\">Create</button>");
    body.push_str("</form></details></div>");

    if notes.is_empty() {
        body.push_str(
            "<p class=\"mb-empty\">This vault has no notes yet. Create one to get started.</p>",
        );
    } else {
        body.push_str("<ul class=\"mb-note-list\" aria-label=\"Notes\">\n");
        for rel in &notes {
            body.push_str("<li><a href=\"/v/");
            push_escaped_attr(&mut body, vault.slug().as_str());
            body.push('/');
            push_escaped_attr(&mut body, &encode_path(rel));
            body.push_str("\"><span class=\"mb-note-icon\" aria-hidden=\"true\">");
            body.push_str(NOTE_MARK);
            body.push_str("</span><span class=\"mb-note-info\"><span class=\"mb-note-name\">");
            let (folder, filename) = rel.rsplit_once('/').unwrap_or(("", rel.as_str()));
            push_escaped_text(&mut body, filename.trim_end_matches(".md"));
            body.push_str("</span><span class=\"mb-note-folder\">");
            push_escaped_text(
                &mut body,
                if folder.is_empty() {
                    "Vault root"
                } else {
                    folder
                },
            );
            body.push_str("</span></span><span class=\"mb-note-arrow\" aria-hidden=\"true\">↗</span></a></li>\n");
        }
        body.push_str("</ul>");
    }
    // The page carries a form, so it needs `form-action 'self'`; the note pages, which render
    // untrusted content and submit nothing, keep the stricter policy.
    page_with(PagePolicy::VaultIndex, vault.name(), &body).into_response()
}

/// What the vault index form submits: a name, not a path the caller composed.
#[derive(Deserialize)]
struct NewNoteForm {
    name: String,
}

/// `POST /v/{slug}/new` — creates a note from the vault index and opens it (§6.10, E17).
///
/// A form post rather than script, because this is the page that has to work before the
/// application does. A `303` afterwards, so the browser lands on the new note with a `GET`
/// and reloading it does not re-post the form.
async fn create_note_from_form(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
    Form(form): Form<NewNoteForm>,
) -> Response {
    let path = note_path_for(&form.name);
    match create_in_vault(&state, &slug, &path, Initial::Default, &headers).await {
        Ok(created) => (
            StatusCode::SEE_OTHER,
            [(
                header::LOCATION,
                format!("/v/{}/{}", slug, encode_path(&created.path)),
            )],
        )
            .into_response(),
        // A denial is the invisibility rule again: the same page an unknown vault gives.
        Err(CreateError::Denied) => not_found_page(),
        Err(error @ (CreateError::InvalidName(_) | CreateError::Exists(_))) => {
            vault_index_page(&state, &slug, &headers, Some(&error.to_string()))
        }
        Err(error) => server_error(&Error::Config(error.to_string())),
    }
}

/// The vault-relative path a name typed on the vault index means.
///
/// Deliberately thin: it appends the extension nobody thinks of as part of a name, and
/// nothing else. Every rule about what is *allowed* stays in `create`, which is the one
/// place that decides — duplicating any of it here would be a second opinion to keep in step.
fn note_path_for(typed: &str) -> String {
    let name = typed.trim();
    if name.ends_with(".md") {
        name.to_string()
    } else {
        format!("{name}.md")
    }
}

/// The JSON denial every workspace route gives, whatever went wrong.
///
/// why: one shape for "no such vault", "you are not a member", "that is not a device id" and
/// "you have saved nothing". Distinguishing them would let an unauthenticated prober map the
/// vaults on a server, which §6.5 says must not be possible.
fn workspace_denied() -> Response {
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "application/json")],
        "{}",
    )
        .into_response()
}

/// The user and store for a workspace request, or `None` if it is denied (E15).
///
/// The user comes from the session, never from the URL: there is no route parameter naming
/// whose layout this is, so there is nothing for a caller to substitute.
fn authorize_workspace(
    state: &AppState,
    slug: &str,
    device: &str,
    headers: &HeaderMap,
) -> Option<(Username, DeviceId, WorkspaceStore)> {
    let vault = state.vault(slug)?;
    let access = state.access_for(vault.slug())?;
    let view = state.authorized_vault(&vault, &access, headers)?;
    // Vault membership, not note-level access: a layout is not a note. A user with no access
    // to this vault at all must not be able to tell it exists.
    if !view.has_any_access().unwrap_or(false) {
        return None;
    }
    let user = state.vault_user(vault.slug(), headers)?;
    let device = DeviceId::parse(device).ok()?;
    Some((user, device, WorkspaceStore::new(vault.root())))
}

#[derive(serde::Serialize)]
struct VaultSummary<'a> {
    slug: &'a str,
    name: &'a str,
}

/// `GET /api/v1/vaults` — the vaults this user can open, for the vault switcher (§8.4).
///
/// Enforcement point E1. Discoverability is `AuthorizedVault::has_any_access`, the same rule
/// the HTML index uses: a vault-wide membership makes even an empty vault discoverable, and a
/// path-specific grant makes it discoverable once it applies to a readable note. A vault this
/// user has no access to is not listed, so the switcher cannot be used to enumerate a server.
async fn vault_index_json(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let mut visible: Vec<VaultSummary<'_>> = Vec::new();
    let vaults = state.vault_snapshot();
    for vault in &vaults {
        let Some(access) = state.access_for(vault.slug()) else {
            continue;
        };
        let Some(view) = state.authorized_vault(vault, &access, &headers) else {
            continue;
        };
        if view.has_any_access().unwrap_or(false) {
            visible.push(VaultSummary {
                slug: vault.slug().as_str(),
                name: vault.name(),
            });
        }
    }

    let body = match serde_json::to_string(&visible) {
        Ok(body) => body,
        Err(error) => return server_error(&Error::Config(error.to_string())),
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

/// The most notes one response will name.
///
/// why: a ceiling at all. The quick switcher ranks client-side (§21.2 budgets it at 80 ms over
/// 10 000 notes), so the whole readable list has to travel — but a vault an order of magnitude
/// larger than the design target should degrade into a truncated list rather than a response
/// nobody can hold. `truncated` says so, so the UI can tell the user instead of silently
/// looking like the note does not exist.
const MAX_NOTE_INDEX: usize = 20_000;

#[derive(serde::Serialize)]
struct NoteIndexResponse {
    notes: Vec<NoteSummary>,
    truncated: bool,
}

#[derive(Debug, Deserialize, Default)]
struct HistoryQuery {
    version: Option<String>,
    from: Option<String>,
    to: Option<String>,
}

#[derive(Debug, Serialize)]
struct HistoryVersion {
    id: String,
    timestamp: u64,
    actor: String,
    bytes: u64,
    content_hash: String,
}

#[derive(Debug, Serialize)]
struct HistoryListResponse {
    versions: Vec<HistoryVersion>,
}

#[derive(Debug, Deserialize)]
struct RestoreHistoryRequest {
    version: String,
}

#[derive(Debug, Serialize)]
struct HistoryDiffResponse {
    from: String,
    to: String,
    parts: Vec<crate::history::DiffPart>,
}

/// `GET /api/v1/vaults/{slug}/history/{note}` — metadata for readable note versions, or one
/// historical Markdown snapshot when `?version=` names it.
///
/// History has the same E1/E5 boundary as note source: the note is resolved through the
/// authorized repository before its derived history directory is even named. A caller cannot
/// probe history by guessing a note path, a version id, or a private note's existence.
async fn note_history(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, note)): AxumPath<(String, String)>,
    Query(query): Query<HistoryQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&vault, &access, &headers) else {
        return workspace_denied();
    };
    let Ok(identity) = view.identity(&note) else {
        return not_found().await;
    };
    let HistoryQuery { version, from, to } = query;
    let history = crate::history::HistoryStore::new(vault.root(), &identity)
        .with_compression(vault.history_compression());
    let has_diff_parameter = from.is_some() || to.is_some();
    if let (Some(from), Some(to)) = (from, to) {
        let requested_from = from.clone();
        let requested_to = to.clone();
        let result =
            tokio::task::spawn_blocking(move || history.diff(&requested_from, &requested_to)).await;
        return match result {
            Ok(Ok(parts)) => json_no_store(&HistoryDiffResponse { from, to, parts }),
            Ok(Err(crate::history::HistoryError::NotFound)) => not_found().await,
            Ok(Err(error)) => server_error(&Error::Config(error.to_string())),
            Err(error) => server_error(&Error::Config(format!("history diff task: {error}"))),
        };
    }
    if has_diff_parameter {
        return not_found().await;
    }
    match version {
        None => match history.list() {
            Ok(snapshots) => json_no_store(&HistoryListResponse {
                versions: snapshots
                    .into_iter()
                    .map(|snapshot| HistoryVersion {
                        id: crate::history::HistoryStore::version_id(&snapshot),
                        timestamp: snapshot.timestamp,
                        actor: snapshot.actor,
                        bytes: snapshot.bytes,
                        content_hash: snapshot.content_hash,
                    })
                    .collect(),
            }),
            Err(error) => server_error(&Error::Config(error.to_string())),
        },
        Some(version) => match history.read(&version) {
            Ok(markdown) => (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "text/markdown; charset=utf-8"),
                    (header::CACHE_CONTROL, "no-store"),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                ],
                markdown,
            )
                .into_response(),
            Err(crate::history::HistoryError::NotFound) => not_found().await,
            Err(error) => server_error(&Error::Config(error.to_string())),
        },
    }
}

/// `POST /api/v1/vaults/{slug}/history/{note}` — restores a historical version as a normal
/// CRDT edit. The source file is flushed before the response, while connected readers receive
/// the same validated update as any other editor transaction.
async fn restore_note_history(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, note)): AxumPath<(String, String)>,
    headers: HeaderMap,
    Json(request): Json<RestoreHistoryRequest>,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&vault, &access, &headers) else {
        return workspace_denied();
    };
    let Ok(identity) = view.identity(&note) else {
        return not_found().await;
    };
    if view.write_path(&identity).is_err() {
        return not_found().await;
    }
    let history = crate::history::HistoryStore::new(vault.root(), &identity)
        .with_compression(vault.history_compression());
    let Ok(markdown) = history.read(&request.version) else {
        return not_found().await;
    };
    let Some(actor) = state.vault_user(vault.slug(), &headers) else {
        return not_found().await;
    };
    let Ok(canonical) = vault.canonical_note(&identity) else {
        return not_found().await;
    };
    match state.security.sync.restore(
        &vault,
        &canonical,
        &markdown,
        actor.as_str(),
        &|slug, note, reader| state.may_read_note(slug, note, reader),
    ) {
        Ok(()) => json_no_store(&serde_json::json!({ "restored": request.version })),
        Err(error) => server_error(&Error::Config(error.to_string())),
    }
}

#[derive(Debug, Serialize)]
struct TrashResponse {
    entries: Vec<TrashEntry>,
}

/// `DELETE /api/v1/vaults/{slug}/notes/{note}` — moves a note to server-owned trash.
///
/// The note is resolved and write-authorized before its path is touched. The sync room is
/// closed first so a pending debounce cannot resurrect the file after it moves.
async fn delete_note(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, note)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&vault, &access, &headers) else {
        return workspace_denied();
    };
    let Ok(identity) = view.identity(&note) else {
        return not_found().await;
    };
    if view.write_path(&identity).is_err() {
        return not_found().await;
    }
    let Some(actor) = state.vault_user(vault.slug(), &headers) else {
        return not_found().await;
    };
    if let Err(error) = state.security.sync.close(&vault, &identity) {
        return server_error(&Error::Config(error.to_string()));
    }
    let store = TrashStore::new(&vault);
    match store.delete(
        &vault,
        &identity,
        actor.as_str(),
        crate::audit::unix_seconds(),
    ) {
        Ok(entry) => {
            let _ = state.maintain_index(&Changes::All);
            if let Err(error) =
                state.audit_note(AuditAction::NoteDeleted, &actor, &vault, &identity)
            {
                return server_error(&error);
            }
            json_no_store(&entry)
        }
        Err(TrashError::NotFound) => not_found().await,
        Err(error) => server_error(&Error::Config(error.to_string())),
    }
}

/// `GET /api/v1/vaults/{slug}/trash` — retained deleted notes visible to this caller.
async fn trash_index(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&vault, &access, &headers) else {
        return workspace_denied();
    };
    let store = TrashStore::new(&vault);
    match store.list(crate::audit::unix_seconds()) {
        Ok(entries) => json_no_store(&TrashResponse {
            entries: entries
                .into_iter()
                .filter(|entry| view.can_read_path(&entry.path))
                .collect(),
        }),
        Err(error) => server_error(&Error::Config(error.to_string())),
    }
}

/// `POST /api/v1/vaults/{slug}/trash/{id}` — restores a deleted note to its original path.
async fn restore_trash(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, id)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&vault, &access, &headers) else {
        return workspace_denied();
    };
    let store = TrashStore::new(&vault);
    let entry = match store
        .list(crate::audit::unix_seconds())
        .ok()
        .and_then(|entries| entries.into_iter().find(|entry| entry.id == id))
    {
        Some(entry) => entry,
        None => return not_found().await,
    };
    if view.write_path(&entry.path).is_err() {
        return not_found().await;
    }
    let Some(actor) = state.vault_user(vault.slug(), &headers) else {
        return not_found().await;
    };
    match store.restore(&vault, &id, crate::audit::unix_seconds()) {
        Ok(restored) => {
            let _ = state.maintain_index(&Changes::All);
            if let Err(error) =
                state.audit_note(AuditAction::NoteRestored, &actor, &vault, &restored.path)
            {
                return server_error(&error);
            }
            json_no_store(&restored)
        }
        Err(TrashError::Occupied) => {
            rename_refused(StatusCode::CONFLICT, "the original note path is occupied")
        }
        Err(TrashError::NotFound) => not_found().await,
        Err(error) => server_error(&Error::Config(error.to_string())),
    }
}

/// `GET /api/v1/vaults/{slug}/notes` — the readable notes, their titles and their conflicts.
///
/// §8.4 for the titles, §3.5 for the unresolved-conflict count the note tree badges with. The
/// count travels here because this is where the tree's data already comes from, and because a
/// badge that needed a note opened to appear would not be a badge.
///
/// Enforcement point E1/E5: the list comes from [`AuthorizedVault::notes`], which is already
/// filtered, and the title cache is only ever handed paths that survived that filter. A note
/// this user cannot read is not named, not counted, and not distinguishable from one that does
/// not exist (§6.5) — and that applies to the conflict count as much as to the title: a number
/// about a note somebody cannot see is still knowledge of a note that does not exist for them.
async fn note_index(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&vault, &access, &headers) else {
        return workspace_denied();
    };
    let Ok(mut readable) = view.notes() else {
        return workspace_denied();
    };
    // A non-member gets the same empty-handed answer as an unknown vault, rather than an
    // empty list that confirms the vault exists.
    if !view.has_any_access().unwrap_or(false) {
        return workspace_denied();
    }

    let truncated = readable.len() > MAX_NOTE_INDEX;
    readable.truncate(MAX_NOTE_INDEX);

    let cache = state.title_cache(vault.slug());
    let notes = cache.summaries(readable.iter().map(String::as_str), |relative| {
        // Through the *authorized* view, so a path that stopped being readable between the
        // listing and the read is refused rather than parsed.
        view.resolve(relative).ok()
    });

    let mut notes = notes;
    for note in &mut notes {
        note.editable = view.may_edit(&note.path);
    }
    // A desktop server vault answered here is offline (online it is forwarded, E37): list
    // the server's notes from the last pass too, so online-only ones stay visible, greyed
    // by the client (§7.6.10). That list was the server's own answer for this same user.
    if state.server_vault(vault.slug().as_str()).is_some() {
        let present: std::collections::HashSet<String> =
            notes.iter().map(|note| note.path.clone()).collect();
        for listed in crate::replica::load_listing(vault.root()) {
            if !present.contains(&listed.path) {
                notes.push(NoteSummary {
                    path: listed.path,
                    title: listed.title,
                    icon: None,
                    conflicts: 0,
                    tasks: Vec::new(),
                    id: None,
                    version: String::new(),
                    editable: false,
                });
            }
        }
    }
    if let Some(index) = state.indexes.get(&vault)
        && let Some(user) = state.vault_user(vault.slug(), &headers)
        && let Ok(mut index) = index.lock()
        && let Ok(reader) = index.reader(&access, &user)
        && let Ok(tasks) = reader.tasks(&mb_index::TaskQuery::default())
    {
        let mut by_path: HashMap<String, Vec<NoteTaskSummary>> = HashMap::new();
        for task in tasks {
            by_path.entry(task.path).or_default().push(NoteTaskSummary {
                block_id: task.block_id,
                text: task.text,
                due: task.due,
                scheduled: task.scheduled,
                start: task.start,
                created: task.created,
                priority: task.priority.map(priority_label).map(str::to_string),
                ordinal: task.ordinal,
            });
        }
        for note in &mut notes {
            if let Some(tasks) = by_path.remove(&note.path) {
                note.tasks = tasks;
            }
        }
    }

    let body = match serde_json::to_string(&NoteIndexResponse { notes, truncated }) {
        Ok(body) => body,
        Err(error) => return server_error(&Error::Config(error.to_string())),
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json"),
            // The list is a list of note titles. Nothing should keep a copy.
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

#[derive(serde::Serialize)]
struct TemplateSummary {
    path: String,
    name: String,
}

#[derive(serde::Serialize)]
struct TemplateIndexResponse {
    folder: String,
    templates: Vec<TemplateSummary>,
}

#[derive(serde::Serialize)]
struct DailyIndexResponse {
    folder: String,
    format: String,
    notes: Vec<DailyNoteSummary>,
    template: Option<String>,
    weekly: PeriodicIndexResponse,
    monthly: PeriodicIndexResponse,
}

#[derive(serde::Serialize)]
struct PeriodicIndexResponse {
    folder: String,
    format: String,
    notes: Vec<DailyNoteSummary>,
    template: Option<String>,
}

#[derive(serde::Serialize)]
struct DailyNoteSummary {
    date: String,
    path: String,
}

/// GET /api/v1/vaults/{slug}/daily — readable daily notes for the calendar.
///
/// The note list comes from AuthorizedVault, so the calendar cannot reveal a date whose note
/// is private. A missing daily note is simply absent; creation remains the ordinary note
/// creation operation and therefore uses the same write permission boundary.
async fn daily_index(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&vault, &access, &headers) else {
        return workspace_denied();
    };
    if !view.has_any_access().unwrap_or(false) {
        return workspace_denied();
    }
    let readable = match view.notes() {
        Ok(paths) => paths,
        Err(_) => return workspace_denied(),
    };
    let (folder, format) = vault.daily_note_config();
    let daily = periodic_index(
        &readable,
        mb_core::daily::Period::Daily,
        folder,
        format,
        &vault,
        vault.daily_note_template(),
    );
    let (weekly_folder, weekly_format) = vault.weekly_note_config();
    let weekly = periodic_index(
        &readable,
        mb_core::daily::Period::Weekly,
        weekly_folder,
        weekly_format,
        &vault,
        vault.weekly_note_template(),
    );
    let (monthly_folder, monthly_format) = vault.monthly_note_config();
    let monthly = periodic_index(
        &readable,
        mb_core::daily::Period::Monthly,
        monthly_folder,
        monthly_format,
        &vault,
        vault.monthly_note_template(),
    );
    let body = match serde_json::to_string(&DailyIndexResponse {
        folder: daily.folder,
        format: daily.format,
        notes: daily.notes,
        template: daily.template,
        weekly,
        monthly,
    }) {
        Ok(body) => body,
        Err(error) => return server_error(&Error::Config(error.to_string())),
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

fn periodic_index(
    readable: &[String],
    period: mb_core::daily::Period,
    folder: String,
    format: String,
    vault: &Vault,
    template_name: String,
) -> PeriodicIndexResponse {
    let prefix = format!("{folder}/");
    let notes = readable
        .iter()
        .filter_map(|path| {
            let date = mb_core::daily::periodic_date_from_path(period, &prefix, &format, path)?;
            Some(DailyNoteSummary {
                date: date.to_string(),
                path: path.clone(),
            })
        })
        .collect();
    let template_path = format!("{}/{}", vault.template_folder(), template_name);
    PeriodicIndexResponse {
        folder,
        format,
        notes,
        template: readable.contains(&template_path).then_some(template_path),
    }
}

/// `GET /api/v1/vaults/{slug}/templates` — readable Markdown templates.
///
/// Templates are ordinary notes under the configured folder. Listing through the authorized
/// repository keeps a template from becoming a side channel for an unreadable note.
async fn template_index(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&vault, &access, &headers) else {
        return workspace_denied();
    };
    if !view.has_any_access().unwrap_or(false) {
        return workspace_denied();
    }
    let folder = vault.template_folder();
    let prefix = format!("{folder}/");
    let templates = match view.notes() {
        Ok(notes) => notes
            .into_iter()
            .filter(|path| path.starts_with(&prefix) && path.ends_with(".md"))
            .map(|path| TemplateSummary {
                name: path
                    .trim_start_matches(&prefix)
                    .trim_end_matches(".md")
                    .to_string(),
                path,
            })
            .collect(),
        Err(_) => return workspace_denied(),
    };
    let body = match serde_json::to_string(&TemplateIndexResponse { folder, templates }) {
        Ok(body) => body,
        Err(error) => return server_error(&Error::Config(error.to_string())),
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

/// `GET /api/v1/vaults/{slug}/templates/{template}` — one readable template body.
async fn template_content(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, template)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&vault, &access, &headers) else {
        return workspace_denied();
    };
    let path = format!("{}/{}", vault.template_folder(), template);
    let Ok(resolved) = view.resolve(&path) else {
        return workspace_denied();
    };
    if !path.ends_with(".md") {
        return workspace_denied();
    }
    match std::fs::read_to_string(resolved) {
        Ok(body) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            body,
        )
            .into_response(),
        Err(_) => workspace_denied(),
    }
}

/// Lists the effective custom emoji entries for a readable vault.
async fn vault_emoji(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&vault, &access, &headers) else {
        return workspace_denied();
    };
    let shared = shared_emoji_root(&state);
    match view.emoji_entries(shared.as_deref()) {
        Ok(entries) => json_no_store(&entries),
        Err(_) => workspace_denied(),
    }
}

#[derive(Debug, Deserialize)]
struct CreateShareLinkRequest {
    note: String,
    #[serde(default)]
    include_embeds: bool,
    #[serde(default)]
    password: Option<String>,
    expires_at: Option<i64>,
    #[serde(default)]
    never_expires: bool,
}

#[derive(Debug, Serialize)]
struct ShareLinkCreated {
    url: String,
    note: String,
    include_embeds: bool,
    expires_at: Option<i64>,
}

#[derive(Debug, Serialize)]
struct ShareLinkView {
    id: i64,
    note: String,
    include_embeds: bool,
    password_protected: bool,
    expires_at: Option<i64>,
    access_count: i64,
    last_accessed_at: Option<i64>,
    revoked_at: Option<i64>,
}

/// Resolves the authenticated session and its database identity for share management.
fn share_manager(
    state: &AppState,
    slug: &str,
    headers: &HeaderMap,
) -> Option<(Username, mb_auth::UserId, Arc<Vault>, Arc<mb_core::Access>)> {
    // why: a person manages their links, from their browser or from their desktop app
    // (E36), but a vault's API token does not — a link outlives the script that made it.
    let user = state
        .authenticated_user(headers)
        .or_else(|| state.device_user(headers))?;
    let vault = state.vault(slug)?;
    let access = state.access_for(vault.slug())?;
    let view = AuthorizedVault::new(&vault, &access, user.clone());
    if !view.has_any_access().ok()? {
        return None;
    }
    let user_id = state
        .security
        .auth
        .lock()
        .ok()?
        .user_by_username(user.as_str())
        .ok()??
        .id;
    Some((user, user_id, vault, access))
}

/// `POST /api/v1/vaults/{slug}/shares` — creates a link for a readable editable note.
async fn create_share_link(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
    peer: PeerIp,
    Json(request): Json<CreateShareLinkRequest>,
) -> Response {
    let Some((user, user_id, vault, access)) = share_manager(&state, &slug, &headers) else {
        return workspace_denied();
    };
    let Ok(note_path) = AuthorizedVault::new(&vault, &access, user.clone()).identity(&request.note)
    else {
        return workspace_denied();
    };
    let Ok(note) = mb_core::NotePath::parse(&note_path) else {
        return workspace_denied();
    };
    if !matches!(
        access.effective_role(&user, &note),
        mb_core::Role::Owner | mb_core::Role::Editor
    ) {
        return workspace_denied();
    }
    if request.never_expires && request.expires_at.is_some() {
        return (StatusCode::BAD_REQUEST, "{}").into_response();
    }
    let expires_at = if request.never_expires {
        None
    } else {
        Some(request.expires_at.unwrap_or_else(|| {
            i64::try_from(crate::audit::unix_seconds())
                .unwrap_or(i64::MAX)
                .saturating_add(30 * 24 * 60 * 60)
        }))
    };
    let token = match state.security.auth.lock() {
        Ok(auth) => match auth.create_share_link(mb_auth::ShareLinkScope {
            vault_slug: slug,
            note_path: note_path.clone(),
            include_embeds: request.include_embeds,
            password: request.password,
            expires_at,
            created_by: user_id,
        }) {
            Ok(token) => token,
            Err(mb_auth::Error::InvalidPassword | mb_auth::Error::InvalidShareExpiry) => {
                return (StatusCode::BAD_REQUEST, "{}").into_response();
            }
            Err(error) => return server_error(&Error::Auth(error.to_string())),
        },
        Err(_) => return server_error(&Error::Auth("authentication lock poisoned".to_string())),
    };
    if let Err(error) = state.audit_share(
        Some(user.as_str()),
        Some(vault.slug().as_str()),
        &note_path,
        AuditResult::Success,
        peer.0,
    ) {
        return server_error(&error);
    }
    let body = ShareLinkCreated {
        url: format!("/s/{}", token.expose_secret()),
        note: note_path,
        include_embeds: request.include_embeds,
        expires_at,
    };
    json_no_store_status(StatusCode::CREATED, &body)
}

/// `GET /api/v1/vaults/{slug}/shares` — lists only links created by this caller.
async fn share_links(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some((_user, user_id, _vault, _access)) = share_manager(&state, &slug, &headers) else {
        return workspace_denied();
    };
    let links = match state.security.auth.lock() {
        Ok(auth) => match auth.list_share_links(user_id, &slug) {
            Ok(links) => links
                .into_iter()
                .map(|link| ShareLinkView {
                    id: link.id.get(),
                    note: link.scope.note_path,
                    include_embeds: link.scope.include_embeds,
                    password_protected: link.scope.password.is_some(),
                    expires_at: link.scope.expires_at,
                    access_count: link.access_count,
                    last_accessed_at: link.last_accessed_at,
                    revoked_at: link.revoked_at,
                })
                .collect::<Vec<_>>(),
            Err(error) => return server_error(&Error::Auth(error.to_string())),
        },
        Err(_) => return server_error(&Error::Auth("authentication lock poisoned".to_string())),
    };
    json_no_store(&links)
}

/// `DELETE /api/v1/vaults/{slug}/shares/{id}` — revokes one caller-owned link.
async fn revoke_share_link(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, id)): AxumPath<(String, i64)>,
    headers: HeaderMap,
    peer: PeerIp,
) -> Response {
    let Some((user, user_id, vault, _access)) = share_manager(&state, &slug, &headers) else {
        return workspace_denied();
    };
    match state.security.auth.lock() {
        Ok(auth) => match auth.revoke_share_link_by_id(user_id, mb_auth::ShareLinkId::from_i64(id))
        {
            Ok(()) => {
                if let Err(error) = state.audit_share(
                    Some(user.as_str()),
                    Some(vault.slug().as_str()),
                    &id.to_string(),
                    AuditResult::Success,
                    peer.0,
                ) {
                    return server_error(&error);
                }
                StatusCode::NO_CONTENT.into_response()
            }
            Err(error) => server_error(&Error::Auth(error.to_string())),
        },
        Err(_) => server_error(&Error::Auth("authentication lock poisoned".to_string())),
    }
}

/// Installs a vault-local pack. Vault-wide emoji administration belongs to owners, not editors.
async fn vault_emoji_upload(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, pack)): AxumPath<(String, String)>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&vault, &access, &headers) else {
        return workspace_denied();
    };
    if !view.is_owner() {
        return workspace_denied();
    }
    let Ok(upload) = serde_json::from_str::<crate::emoji::Upload>(&body) else {
        return emoji_upload_error(StatusCode::BAD_REQUEST);
    };
    let root = vault
        .root()
        .join(".memberberry")
        .join("emoji")
        .join("packs");
    emoji_upload_response(crate::emoji::install(&root, &pack, upload))
}

async fn vault_emoji_packs(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&vault, &access, &headers) else {
        return workspace_denied();
    };
    if !view.is_owner() {
        return workspace_denied();
    }
    let root = vault
        .root()
        .join(".memberberry")
        .join("emoji")
        .join("packs");
    match crate::emoji::list(&root) {
        Ok(packs) => json_no_store(&packs),
        Err(_) => workspace_denied(),
    }
}

async fn vault_emoji_delete(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, pack)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&vault, &access, &headers) else {
        return workspace_denied();
    };
    if !view.is_owner() {
        return workspace_denied();
    }
    let root = vault
        .root()
        .join(".memberberry")
        .join("emoji")
        .join("packs");
    emoji_pack_delete_response(crate::emoji::remove(&root, &pack))
}

/// The vault, when the authenticated caller is its vault-wide owner (§11.2, §20.1).
///
/// Every settings route answers a non-owner exactly as it answers an unknown vault. Server
/// admin grants nothing here (`AGENTS.md` §3.1): an admin who is not an owner is refused.
fn settings_owner(state: &AppState, slug: &str, headers: &HeaderMap) -> Option<Arc<Vault>> {
    let vault = state.vault(slug)?;
    let access = state.access_for(vault.slug())?;
    let view = state.authorized_vault(&vault, &access, headers)?;
    view.is_owner().then_some(vault)
}

fn local_emoji_root(vault: &Vault) -> PathBuf {
    vault
        .root()
        .join(".memberberry")
        .join("emoji")
        .join("packs")
}

/// One emoji row on the settings page: local rows are editable, shared ones are not.
#[derive(Debug, Serialize)]
struct SettingsEmoji {
    shortcode: String,
    aliases: Vec<String>,
    pack: String,
    file: String,
    shared: bool,
}

#[derive(Debug, Serialize)]
struct SettingsView {
    theme: &'static str,
    accent: Option<String>,
    emoji: Vec<SettingsEmoji>,
}

/// `GET /api/v1/vaults/{slug}/settings` — appearance and the effective emoji, owner only.
async fn vault_settings_load(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = settings_owner(&state, &slug, &headers) else {
        return workspace_denied();
    };
    let local = local_emoji_root(&vault);
    let shared = shared_emoji_root(&state);
    let entries = match crate::emoji::resolve(shared.as_deref(), &local) {
        Ok(entries) => entries,
        Err(error) => {
            eprintln!("memberberry settings: {error}");
            return emoji_upload_error(StatusCode::CONFLICT);
        }
    };
    let emoji = entries
        .into_iter()
        .map(|entry| SettingsEmoji {
            shared: !entry.path.starts_with(&local),
            shortcode: entry.shortcode,
            aliases: entry.aliases,
            pack: entry.pack,
            file: entry.file,
        })
        .collect();
    json_no_store(&SettingsView {
        theme: vault.theme(),
        accent: vault.accent().map(|accent| accent.as_str().to_string()),
        emoji,
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsUpdate {
    theme: String,
    accent: Option<String>,
}

/// `PUT /api/v1/vaults/{slug}/settings` — replaces the vault's default theme and accent.
async fn vault_settings_save(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let Some(vault) = settings_owner(&state, &slug, &headers) else {
        return workspace_denied();
    };
    let Ok(update) = serde_json::from_str::<SettingsUpdate>(&body) else {
        return emoji_upload_error(StatusCode::BAD_REQUEST);
    };
    let Some(theme) = crate::settings::parse_theme(&update.theme) else {
        return emoji_upload_error(StatusCode::BAD_REQUEST);
    };
    let accent = match update.accent.as_deref() {
        None => None,
        Some(value) => match crate::settings::Accent::parse(value) {
            Some(accent) => Some(accent),
            None => return emoji_upload_error(StatusCode::BAD_REQUEST),
        },
    };
    let appearance = crate::settings::Appearance { theme, accent };
    match crate::settings::write(vault.root(), &appearance) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error @ crate::settings::Error::Malformed(_)) => {
            eprintln!("memberberry settings: {error}");
            emoji_upload_error(StatusCode::CONFLICT)
        }
        Err(error) => server_error(&Error::Config(error.to_string())),
    }
}

/// `DELETE /api/v1/vaults/{slug}/emoji-entries/{shortcode}` — removes one local emoji.
async fn vault_emoji_entry_delete(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, shortcode)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = settings_owner(&state, &slug, &headers) else {
        return workspace_denied();
    };
    emoji_entry_response(crate::emoji::remove_entry(
        &local_emoji_root(&vault),
        &shortcode,
    ))
}

/// `DELETE …/emoji-entries/{shortcode}/aliases/{alias}` — removes one alias of a local emoji.
async fn vault_emoji_alias_delete(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, shortcode, alias)): AxumPath<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = settings_owner(&state, &slug, &headers) else {
        return workspace_denied();
    };
    emoji_entry_response(crate::emoji::remove_alias(
        &local_emoji_root(&vault),
        &shortcode,
        &alias,
    ))
}

fn emoji_entry_response(result: Result<(), crate::emoji::Error>) -> Response {
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        // why: the caller is already the owner, so "no such emoji" reveals nothing — but it
        // is still the same 404 a stranger gets, which keeps the route's answers uniform.
        Err(crate::emoji::Error::Invalid { .. }) => workspace_denied(),
        Err(error) => server_error(&Error::Config(error.to_string())),
    }
}

/// Installs a server-shared pack. This is the one emoji operation requiring server admin.
async fn shared_emoji_upload(
    State(state): State<Arc<AppState>>,
    AxumPath(pack): AxumPath<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if !state.is_server_admin(&headers) {
        return workspace_denied();
    }
    let Some(data_dir) = state.data_dir.as_ref() else {
        return emoji_upload_error(StatusCode::SERVICE_UNAVAILABLE);
    };
    let Ok(upload) = serde_json::from_str::<crate::emoji::Upload>(&body) else {
        return emoji_upload_error(StatusCode::BAD_REQUEST);
    };
    let root = data_dir.join("emoji").join("packs");
    emoji_upload_response(crate::emoji::install(&root, &pack, upload))
}

async fn shared_emoji_delete(
    State(state): State<Arc<AppState>>,
    AxumPath(pack): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !state.is_server_admin(&headers) {
        return workspace_denied();
    }
    let Some(data_dir) = state.data_dir.as_ref() else {
        return emoji_upload_error(StatusCode::SERVICE_UNAVAILABLE);
    };
    emoji_pack_delete_response(crate::emoji::remove(
        &data_dir.join("emoji").join("packs"),
        &pack,
    ))
}

fn emoji_upload_response(result: Result<(), crate::emoji::Error>) -> Response {
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(crate::emoji::Error::Conflict(_)) => emoji_upload_error(StatusCode::CONFLICT),
        Err(crate::emoji::Error::Invalid { .. }) => emoji_upload_error(StatusCode::BAD_REQUEST),
        Err(crate::emoji::Error::Io { .. }) => {
            emoji_upload_error(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

fn emoji_upload_error(status: StatusCode) -> Response {
    status.into_response()
}

fn emoji_pack_delete_response(result: Result<(), crate::emoji::Error>) -> Response {
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(crate::emoji::Error::Invalid { .. }) => emoji_upload_error(StatusCode::BAD_REQUEST),
        Err(crate::emoji::Error::Io { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            emoji_upload_error(StatusCode::NOT_FOUND)
        }
        Err(crate::emoji::Error::Conflict(_) | crate::emoji::Error::Io { .. }) => {
            emoji_upload_error(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Serves one custom emoji image only after the caller passes the vault ACL.
async fn vault_emoji_asset(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, asset)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&vault, &access, &headers) else {
        return workspace_denied();
    };
    let mut components = asset.split('/');
    let Some(pack) = components.next() else {
        return workspace_denied();
    };
    let Some(file) = components.next() else {
        return workspace_denied();
    };
    if components.next().is_some() || pack.is_empty() || file.is_empty() {
        return workspace_denied();
    }
    let shared = shared_emoji_root(&state);
    let entries = match view.emoji_entries(shared.as_deref()) {
        Ok(entries) => entries,
        Err(_) => return workspace_denied(),
    };
    let Some(entry) = entries
        .iter()
        .find(|entry| entry.pack == pack && entry.file == file)
    else {
        return workspace_denied();
    };
    let Ok(path) = entry.path.join(&entry.file).canonicalize() else {
        return workspace_denied();
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return workspace_denied();
    };
    let content_type = match path.extension().and_then(|extension| extension.to_str()) {
        Some("gif") => "image/gif",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("png") => "image/png",
        _ => return workspace_denied(),
    };
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        bytes,
    )
        .into_response()
}

fn shared_emoji_root(state: &AppState) -> Option<PathBuf> {
    state
        .data_dir
        .as_ref()
        .map(|directory| directory.join("emoji").join("packs"))
}

#[derive(serde::Serialize)]
struct BacklinksResponse {
    /// The canonical identity the backlinks were resolved for, so the client can tell that
    /// its request for `[[Roadmap]]` landed on `Projects/Roadmap.md`.
    note: String,
    sources: Vec<BacklinkSource>,
    /// Notes whose text names this one without linking to it (§9.5). Never overlaps
    /// `sources`: a note that links here is a backlink, and listing it in both would make
    /// the panel report the same relationship twice.
    mentions: Vec<MentionSource>,
}

#[derive(serde::Serialize)]
struct BacklinkSource {
    path: String,
    title: Option<String>,
    links: Vec<BacklinkEntry>,
}

#[derive(serde::Serialize)]
struct MentionSource {
    path: String,
    title: Option<String>,
    contexts: Vec<String>,
}

/// How many mentioning *blocks* one response may carry.
///
/// A cap rather than a page, because the panel is a sidebar and not a result list: a note
/// called `Notes` matches a large fraction of a vault, and the honest answer to that is a
/// bounded list plus §14.3's search pane, not scrolling. §9.5 records the limit.
const MAX_MENTIONS: usize = 50;

#[derive(serde::Serialize)]
struct BacklinkEntry {
    context: Option<String>,
    source_block: Option<String>,
    embed: bool,
    /// `none`, `heading` or `block` — the same vocabulary as `links.anchor_kind` (§9.1).
    anchor_kind: &'static str,
    anchor: Option<String>,
    target_raw: String,
}

/// `GET /api/v1/vaults/{slug}/backlinks/{note}` — inbound links and unlinked mentions (§9.5).
///
/// Enforcement point **E8**. Three filters, and it is worth knowing which one does what:
/// `authorized_vault` establishes that this user may read the *target* at all (E1), the
/// index [`Reader`](mb_index::Reader) is constructed from the live ACL so the *sources* are
/// filtered server-side (E5), and link resolution runs against readable candidates only, so
/// an edge into a note this user cannot read does not exist (E9).
///
/// Mentions come from the same reader and are therefore under the same three filters, with
/// the readable set entering the Tantivy query as a required clause rather than filtering
/// its results (§14.1). They leak more than a backlink would if they were unfiltered: a
/// mention carries a *sentence* from the mentioning note, not just its title.
///
/// A target the user cannot read answers exactly as a missing one does — the empty-handed
/// `workspace_denied`, not an empty list, because an empty list confirms the note exists.
async fn note_backlinks(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, note)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(user) = state.vault_user(vault.slug(), &headers) else {
        return workspace_denied();
    };
    let view = AuthorizedVault::new(&vault, &access, user.clone());
    let Ok(identity) = view.identity(&note) else {
        return workspace_denied();
    };
    let Some(index) = state.indexes.get(&vault) else {
        return server_error(&Error::Config("no index for this vault".to_string()));
    };
    let Ok(mut index) = index.lock() else {
        return server_error(&Error::Config("the index lock is poisoned".to_string()));
    };
    let found = index.reader(&access, &user).and_then(|reader| {
        let sources = reader.backlinks(&identity)?;
        let mentions = reader.unlinked_mentions(&identity, MAX_MENTIONS)?;
        Ok((sources, mentions))
    });
    let (sources, mentions) = match found {
        Ok(found) => found,
        Err(error) => return server_error(&Error::Config(error.to_string())),
    };

    let body = BacklinksResponse {
        note: identity,
        sources: sources
            .into_iter()
            .map(|group| BacklinkSource {
                path: group.path,
                title: group.title,
                links: group.links.into_iter().map(entry_of).collect(),
            })
            .collect(),
        mentions: mentions
            .into_iter()
            .map(|group| MentionSource {
                path: group.path,
                title: group.title,
                contexts: group.contexts,
            })
            .collect(),
    };
    let body = match serde_json::to_string(&body) {
        Ok(body) => body,
        Err(error) => return server_error(&Error::Config(error.to_string())),
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json"),
            // Note titles and note text. Nothing should keep a copy.
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

#[derive(serde::Deserialize)]
struct GraphQuery {
    /// How far to walk, 1–3 (§9.4). Clamped by `mb-index` rather than rejected: a bad value
    /// in a sidebar control is a picture the user did not ask for, not an error to show them.
    #[serde(default)]
    hops: Option<u8>,
}

#[derive(serde::Serialize)]
struct GraphResponse {
    /// The canonical identity the graph was drawn for, so the client can tell that its
    /// request for `Roadmap` landed on `Projects/Roadmap.md`.
    note: String,
    /// The walk actually performed, after clamping — the control shows this, not what it
    /// asked for.
    hops: u8,
    /// Whether the node cap cut the neighbourhood short (§9.4's "showing 2,000 of 10,431").
    truncated: bool,
    nodes: Vec<GraphNodeEntry>,
    edges: Vec<GraphEdgeEntry>,
}

#[derive(serde::Serialize)]
struct GraphNodeEntry {
    /// `n:<path>` or `g:<name>` — unique in this graph, and what an edge names.
    key: String,
    /// `None` for a ghost, which has no note behind it (§6.5 makes unreadable and absent
    /// one state, so the client is not told which it is looking at).
    path: Option<String>,
    label: String,
    hop: u8,
}

#[derive(serde::Serialize)]
struct GraphEdgeEntry {
    source: String,
    target: String,
    embed: bool,
}

/// `GET /api/v1/vaults/{slug}/graph/{note}` — the local graph (§9.4).
///
/// Enforcement point **E9**, and the same three filters as [`note_backlinks`]: membership
/// plus a readable origin through `AuthorizedVault` (E1), a `Reader` built from the live
/// ACL so every node comes from the readable set (E5), and resolution against readable
/// candidates only — so an edge into a note this caller cannot see is never formed.
///
/// What that leaves is a **ghost**: a link whose target resolves to nothing. §6.5 requires
/// an unreadable note and one nobody has written to be the same state, so they are the same
/// node, carrying the name the *source* note spells — text the caller can already read,
/// since an unreadable source has no node at all.
///
/// An origin the caller cannot read answers exactly as a missing one does.
async fn note_graph(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, note)): AxumPath<(String, String)>,
    Query(query): Query<GraphQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(user) = state.vault_user(vault.slug(), &headers) else {
        return workspace_denied();
    };
    let view = AuthorizedVault::new(&vault, &access, user.clone());
    let Ok(identity) = view.identity(&note) else {
        return workspace_denied();
    };
    let Some(index) = state.indexes.get(&vault) else {
        return server_error(&Error::Config("no index for this vault".to_string()));
    };
    let Ok(mut index) = index.lock() else {
        return server_error(&Error::Config("the index lock is poisoned".to_string()));
    };
    let hops = query.hops.unwrap_or(1).clamp(1, mb_index::MAX_HOPS);
    let graph = match index
        .reader(&access, &user)
        .and_then(|reader| reader.neighbourhood(&identity, hops))
    {
        Ok(graph) => graph,
        Err(error) => return server_error(&Error::Config(error.to_string())),
    };

    json_no_store(&GraphResponse {
        note: identity,
        hops,
        truncated: graph.truncated,
        nodes: graph
            .nodes
            .into_iter()
            .map(|node| GraphNodeEntry {
                key: node.key,
                path: node.path,
                label: node.label,
                hop: node.hop,
            })
            .collect(),
        edges: graph
            .edges
            .into_iter()
            .map(|edge| GraphEdgeEntry {
                source: edge.source,
                target: edge.target,
                embed: edge.embed,
            })
            .collect(),
    })
}

#[derive(serde::Deserialize)]
struct VaultGraphQuery {
    /// The most nodes to draw, highest degree first — §9.4's "showing 2,000 of 10,431".
    ///
    /// Absent means as many as `mb-index` will give, which is `MAX_VAULT_GRAPH`. The client
    /// chooses it because the cap is a device question: §9.4 caps the *phone* honestly, and
    /// which device is asking is not something the server should be inferring from a header.
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(serde::Serialize)]
struct VaultGraphResponse {
    /// How many nodes the readable vault has, before the cap.
    total: usize,
    truncated: bool,
    nodes: Vec<VaultNodeEntry>,
    /// Edges as flat triples: source index, target index, `1` for an embed and `0` for a
    /// link — indices into `nodes` rather than keys.
    ///
    /// why: this is the one payload in the project written for size rather than for reading.
    /// A vault of ten thousand notes carries tens of thousands of edges, and as objects
    /// naming their endpoints by key that is megabytes of repeated path strings; as triples
    /// it is a few hundred kilobytes that the client reads straight into a `Uint32Array` and
    /// transfers to the layout worker without allocating an object per edge (§21.2's graph
    /// row, and §21.3's rule about the main thread). The cost is a format that has to be
    /// validated rather than trusted, which `web/src/shell/vault-graph.ts` does.
    edges: Vec<u32>,
}

#[derive(serde::Serialize)]
struct VaultNodeEntry {
    /// `n:<path>` or `g:<name>` — unique in this graph, and what an edge's index names.
    key: String,
    /// `None` for a ghost, which has no note behind it (§6.5).
    path: Option<String>,
    label: String,
    /// The note's frontmatter `icon` (§4.2), drawn on the node above §9.4's zoom threshold.
    icon: Option<String>,
    /// Edges touching this node in the whole vault, not in the drawn picture (§9.4).
    degree: u32,
    /// Words in the note, `0` for a ghost — §9.4's other node size.
    words: u32,
    /// `YYYY-MM-DD` for the creation scrubber, or `None` when the note says nothing.
    created: Option<String>,
    /// The note's full tags, folded — a prefix filter is a string prefix on the client.
    tags: Vec<String>,
}

/// `GET /api/v1/vaults/{slug}/graph` — the whole-vault graph (§9.4).
///
/// Enforcement point **E9**, and the same story as [`note_graph`] with one difference worth
/// stating: there is no note in the path, so there is nothing to resolve and nothing whose
/// absence could be informative. Membership is checked by [`vault_query`] and the readable
/// set does the rest — a member who may read nothing gets an empty graph, which is what a
/// vault of notes they cannot read looks like from where they stand (§6.5).
///
/// The cap is honest rather than silent: `total` is the readable node count *before* it, so
/// the picture can say "showing 2,000 of 10,431" — a count over the readable set, never over
/// the vault.
async fn vault_graph(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    Query(query): Query<VaultGraphQuery>,
    headers: HeaderMap,
) -> Response {
    let Some((access, user, index)) = vault_query(&state, &slug, &headers) else {
        return workspace_denied();
    };
    let Ok(mut index) = index.lock() else {
        return server_error(&Error::Config("the index lock is poisoned".to_string()));
    };
    let graph = match index
        .reader(&access, &user)
        .and_then(|reader| reader.vault_graph(query.limit))
    {
        Ok(graph) => graph,
        Err(error) => return server_error(&Error::Config(error.to_string())),
    };

    let positions: HashMap<&str, u32> = graph
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(at, node)| u32::try_from(at).ok().map(|at| (node.key.as_str(), at)))
        .collect();
    let mut edges: Vec<u32> = Vec::with_capacity(graph.edges.len() * 3);
    for edge in &graph.edges {
        // why: by construction both ends are nodes — `mb-index` builds an edge's endpoints
        // out of the node set itself and a property test holds it. Dropping rather than
        // asserting because the wire format cannot express a dangling index: an edge naming
        // a node that is not there would be read as an edge to whichever node landed at that
        // position, which is worse than a missing line.
        let (Some(source), Some(target)) = (
            positions.get(edge.source.as_str()),
            positions.get(edge.target.as_str()),
        ) else {
            continue;
        };
        edges.extend_from_slice(&[*source, *target, u32::from(edge.embed)]);
    }

    json_no_store(&VaultGraphResponse {
        total: graph.total,
        truncated: graph.truncated,
        nodes: graph
            .nodes
            .into_iter()
            .map(|node| VaultNodeEntry {
                key: node.key,
                path: node.path,
                label: node.label,
                icon: node.icon,
                degree: node.degree,
                words: node.words,
                created: node.created,
                tags: node.tags,
            })
            .collect(),
        edges,
    })
}

#[derive(serde::Serialize)]
struct TagIndexResponse {
    tags: Vec<TagEntry>,
}

#[derive(serde::Serialize)]
struct TagEntry {
    /// The prefix as somebody wrote it — the spelling most notes use (§9.3).
    tag: String,
    /// Its folded form, which is the tag's identity and what the notes route is asked by.
    key: String,
    /// How many readable notes carry this tag or one nested under it.
    notes: usize,
}

#[derive(serde::Serialize)]
struct TaggedNotesResponse {
    /// The prefix this answers for, echoed exactly as it was asked.
    ///
    /// why: echoed rather than normalized. Matching is case- and composition-insensitive and
    /// `mb-index` owns that rule (§9.3); folding the echo here would be a second copy of it,
    /// and a second copy is a second answer the day one of them changes.
    tag: String,
    notes: Vec<TaggedNote>,
}

#[derive(serde::Serialize)]
struct TaggedNote {
    path: String,
    title: Option<String>,
}

fn rewrite_links_by_default() -> bool {
    true
}

/// What the client asks a rename to do. `kind` decides which of §6.6's two mechanisms runs.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RenameRequest {
    Folder {
        from: String,
        to: String,
    },
    /// `from` is anything a link can name; `to` is a vault-relative path ending in `.md`.
    Note {
        from: String,
        to: String,
        #[serde(default)]
        title: Option<String>,
        /// `false` moves the file only: no link or title is rewritten (§7.6.9).
        #[serde(default = "rewrite_links_by_default")]
        links: bool,
    },
    /// `from` is a tag or a tag prefix; every tag nested under it moves with it (§9.3).
    Tag {
        from: String,
        to: String,
    },
    /// `from` is a vault-local custom emoji's canonical shortcode (§11.2).
    Emoji {
        from: String,
        to: String,
    },
}

#[derive(Debug, serde::Serialize)]
struct RenameResponse {
    /// The new path, or the new tag.
    to: String,
    /// Readable notes whose references were rewritten — see the note on counts below.
    notes: usize,
    /// References rewritten in those notes.
    references: usize,
}

/// `POST /api/v1/vaults/{slug}/rename` — rename a note or a tag, links included (§6.6).
///
/// Enforcement point **E14**, and the only route whose work reaches outside the caller's
/// readable set. `rename.rs` argues why that is allowed and what keeps it contained; the
/// three things this route is responsible for are:
///
/// - **One denial.** A vault the caller is not in, a note they cannot read, a note that is
///   not there and a note they may read but not write are one `404` with an empty body —
///   the same `workspace_denied` every other content route answers with (§6.5).
/// - **The counts are the caller's own.** `notes` and `references` count only notes this
///   caller can read. The rewrite may well have touched more; how many more is a fact about
///   notes that do not exist for them, so it goes to the audit log and not into this reply.
/// - **The work is blocking.** It walks the vault, reads every linking note and sweeps the
///   index twice, so it runs on a blocking thread rather than stalling the runtime.
async fn rename(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
    Json(request): Json<RenameRequest>,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(user) = state.vault_user(vault.slug(), &headers) else {
        return workspace_denied();
    };
    let Some(index) = state.indexes.get(&vault) else {
        return server_error(&Error::Config("no index for this vault".to_string()));
    };
    let worker = Arc::clone(&state);
    let slug = vault.slug().clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let Some(vault) = worker.vault(slug.as_str()) else {
            return Err(RenameError::Denied);
        };
        let rename = Rename::new(
            &vault,
            &access,
            user,
            &index,
            worker.sync_registry(),
            worker.audit_log(),
        );
        match request {
            RenameRequest::Note {
                from,
                to,
                links: false,
                ..
            } => rename.move_only(&from, &to),
            RenameRequest::Note {
                from, to, title, ..
            } => rename.note_with_title(&from, &to, title.as_deref()),
            RenameRequest::Tag { from, to } => rename.tag(&from, &to),
            RenameRequest::Emoji { from, to } => {
                rename.emoji(&from, &to, shared_emoji_root(&worker).as_deref())
            }
            RenameRequest::Folder { from, to } => rename.folder(&from, &to),
        }
    })
    .await;
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => return server_error(&Error::Config(error.to_string())),
    };
    match outcome {
        Ok(renamed) => json_no_store(&RenameResponse {
            to: renamed.to,
            notes: renamed.notes,
            references: renamed.references,
        }),
        Err(RenameError::Denied) => workspace_denied(),
        // The name in these two came from the caller, so repeating it reveals nothing they
        // did not already send.
        Err(error @ (RenameError::InvalidName(_) | RenameError::Exists(_))) => {
            rename_refused(StatusCode::BAD_REQUEST, &error.to_string())
        }
        Err(error @ RenameError::Unverified) => {
            rename_refused(StatusCode::CONFLICT, &error.to_string())
        }
        Err(error) => server_error(&Error::Config(error.to_string())),
    }
}

/// What `POST /api/v1/vaults/{slug}/notes` is asked for: where to put the new note.
#[derive(Deserialize)]
struct CreateNoteRequest {
    /// Vault-relative and ending in `.md`. The client turns a typed name into one.
    path: String,
    #[serde(default)]
    content: Option<String>,
    /// A lib0 v1 CRDT history, base64, that the note starts from instead of `content`
    /// (§7.6.9). Sent by desktop replicas uploading a note they created.
    #[serde(default)]
    state: Option<String>,
}

#[derive(Serialize)]
struct FolderList {
    folders: Vec<String>,
}

async fn folder_index(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&vault, &access, &headers) else {
        return workspace_denied();
    };
    if !view.has_any_access().unwrap_or(false) {
        return workspace_denied();
    }
    match view.empty_folders() {
        Ok(folders) => json_no_store(&FolderList { folders }),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[derive(Deserialize)]
struct DeleteFolderRequest {
    path: String,
    confirmation: Option<String>,
}

/// Deletes an E32-authorized subtree; confirmation is checked against current contents.
async fn delete_folder(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
    Json(request): Json<DeleteFolderRequest>,
) -> Response {
    use crate::repository::{AuthorizedVault, FolderDeleteError};
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(user) = state.vault_user(vault.slug(), &headers) else {
        return workspace_denied();
    };
    let worker = Arc::clone(&state);
    let outcome = tokio::task::spawn_blocking(move || {
        let view = AuthorizedVault::new(&vault, &access, user.clone());
        let outcome = view.delete_folder(
            &request.path,
            request.confirmation.as_deref(),
            worker.sync_registry(),
            crate::audit::unix_seconds(),
        );
        // why: I/O failure can follow a partial deletion; the derived index must catch up.
        if !matches!(
            outcome,
            Err(FolderDeleteError::Denied | FolderDeleteError::ConfirmationRequired)
        ) {
            for error in worker.maintain_index(&Changes::All) {
                eprintln!("memberberry: folder deletion index refresh failed: {error}");
            }
        }
        if let Ok(notes) = &outcome {
            for path in notes.iter().chain(std::iter::once(&request.path)) {
                if let Err(error) = worker.audit_note(AuditAction::NoteDeleted, &user, &vault, path)
                {
                    eprintln!("memberberry: folder deletion audit failed: {error}");
                }
            }
        }
        outcome
    })
    .await;
    match outcome {
        Ok(Ok(_)) => {
            let mut response = StatusCode::NO_CONTENT.into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Ok(Err(FolderDeleteError::Denied)) => workspace_denied(),
        Ok(Err(FolderDeleteError::ConfirmationRequired)) => rename_refused(
            StatusCode::CONFLICT,
            "type the folder name to confirm deletion",
        ),
        Ok(Err(error @ FolderDeleteError::Unavailable(_))) => {
            eprintln!("memberberry: {error}");
            rename_refused(
                StatusCode::SERVICE_UNAVAILABLE,
                "folder deletion could not be completed; refresh before trying again",
            )
        }
        Err(error) => {
            eprintln!("memberberry: folder deletion worker failed: {error}");
            rename_refused(
                StatusCode::SERVICE_UNAVAILABLE,
                "folder deletion could not be completed; refresh before trying again",
            )
        }
    }
}

async fn create_folder(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
    Json(request): Json<CreateNoteRequest>,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(user) = state.vault_user(vault.slug(), &headers) else {
        return workspace_denied();
    };
    let Some(index) = state.indexes.get(&vault) else {
        return workspace_denied();
    };
    match CreateNote::new(&vault, &access, user, &index).folder(&request.path) {
        Ok(created) => json_no_store(&CreateNoteResponse { path: created.path }),
        Err(CreateError::Denied) => workspace_denied(),
        Err(error @ (CreateError::InvalidName(_) | CreateError::Exists(_))) => {
            rename_refused(StatusCode::BAD_REQUEST, &error.to_string())
        }
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

/// `POST /api/v1/vaults/{slug}/notes` — creates a note and says where it landed (§6.10, E17).
///
/// The workspace's half of note creation. Its sibling is the form on the vault index page,
/// which exists because this one cannot be reached from a vault with no notes: the shell is
/// only served from a note URL, so a fresh vault has nothing to load it from. Both call the
/// same [`CreateNote`], so there is one enforcement point and not two.
async fn create_note(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
    Json(request): Json<CreateNoteRequest>,
) -> Response {
    let initial = match (request.content, request.state) {
        (Some(_), Some(_)) => {
            return rename_refused(StatusCode::BAD_REQUEST, "send content or state, not both");
        }
        (_, Some(encoded)) => {
            use base64::Engine as _;
            match base64::engine::general_purpose::STANDARD.decode(encoded.as_bytes()) {
                Ok(bytes) => Initial::State(bytes),
                Err(_) => {
                    return rename_refused(
                        StatusCode::BAD_REQUEST,
                        &CreateError::InvalidHistory.to_string(),
                    );
                }
            }
        }
        (Some(body), None) => Initial::Body(body),
        (None, None) => Initial::Default,
    };
    match create_in_vault(&state, &slug, &request.path, initial, &headers).await {
        Ok(created) => json_no_store(&CreateNoteResponse { path: created.path }),
        Err(CreateError::Denied) => workspace_denied(),
        // Both of these name a string the caller sent us, so echoing it reveals nothing they
        // did not already know — and `Exists` is only reachable once they have proved they
        // may write there, which for `Owner`/`Editor` also means they may read it.
        Err(
            error @ (CreateError::InvalidName(_)
            | CreateError::Exists(_)
            | CreateError::InvalidHistory),
        ) => rename_refused(StatusCode::BAD_REQUEST, &error.to_string()),
        Err(error) => server_error(&Error::Config(error.to_string())),
    }
}

/// What a new note starts as.
#[derive(Debug)]
enum Initial {
    /// The vault's usual new-note body.
    Default,
    /// Caller-provided Markdown.
    Body(String),
    /// A caller-provided CRDT history (§7.6.9).
    State(Vec<u8>),
}

#[derive(serde::Serialize)]
struct CreateNoteResponse {
    path: String,
}

#[derive(Debug, Deserialize)]
struct ClipRequest {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    html: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    folder: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    template: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    media: Vec<ClipMedia>,
}

#[derive(Debug, Deserialize)]
struct ClipMedia {
    path: String,
    #[serde(default)]
    alt: String,
}

#[derive(Debug)]
struct ClipActor {
    user: Username,
    token_role: Option<mb_core::Role>,
}

#[derive(Debug, Serialize)]
struct ClipResponse {
    path: String,
    source: String,
}

/// `POST /api/v1/vaults/{slug}/clip` — imports a URL or supplied HTML (§16.3).
async fn clip_note(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
    Json(request): Json<ClipRequest>,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(actor) = state.clip_actor(vault.slug(), &headers) else {
        return workspace_denied();
    };
    let source = match request.url.as_deref() {
        Some(value) => match crate::clip::validate_url(value) {
            Ok(url) => Some(url),
            Err(_) => return clip_denied(),
        },
        None if request.html.is_none() && request.text.is_none() && request.media.is_empty() => {
            return clip_denied();
        }
        None => None,
    };
    let generated_path = request.path.is_none();
    let path = request.path.clone().unwrap_or_else(|| {
        clip_path(
            request.folder.as_deref(),
            request.title.as_deref(),
            source.as_ref(),
        )
    });
    let Some(note_path) = mb_core::NotePath::parse(&path).ok() else {
        return clip_denied();
    };
    if !crate::clip::may_write(access.as_ref(), &actor.user, &note_path, actor.token_role) {
        return workspace_denied();
    }
    if !state.allow_clip(vault.slug(), &actor.user) {
        return clip_rate_limited();
    }
    if request
        .media
        .iter()
        .any(|media| !state.staged_media(vault.slug(), &actor.user, &media.path))
    {
        return clip_denied();
    }
    let prepared = tokio::time::timeout(crate::clip::MAX_CLIP_DURATION, async {
        let (html, resolved_source) = match request.html {
            Some(html) if html.len() <= crate::clip::MAX_HTML_BYTES => {
                (html, source.as_ref().map(ToString::to_string))
            }
            Some(_) => return Err(()),
            None => match source.as_ref() {
                Some(source) => crate::clip::fetch(source.as_str())
                    .await
                    .map(|(html, source)| (html, Some(source)))
                    .map_err(|_| ())?,
                None => (String::new(), None),
            },
        };
        let html = match resolved_source.as_deref() {
            Some(source) => crate::clip::rehost_images(&html, source, &vault).await,
            None => html,
        };
        Ok::<_, ()>((html, resolved_source))
    })
    .await;
    let Ok(Ok((html, source))) = prepared else {
        return clip_denied();
    };
    let mut document = mb_core::from_html(&html);
    if let Some(text) = request.text.filter(|value| !value.trim().is_empty()) {
        document.blocks.insert(
            0,
            mb_core::Block::new(mb_core::BlockKind::Paragraph(vec![mb_core::Inline::Text(
                text,
            )])),
        );
    }
    for media in request.media {
        document
            .blocks
            .push(mb_core::Block::new(mb_core::BlockKind::Paragraph(vec![
                mb_core::Inline::Image {
                    dest: media.path,
                    alt: media.alt,
                },
            ])));
    }
    if let Some(source) = source.as_ref() {
        document.frontmatter.extra.insert(
            "source".to_string(),
            mb_core::frontmatter::YamlValue::Scalar(source.clone()),
        );
        let Some(host) = reqwest::Url::parse(source)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
        else {
            return clip_denied();
        };
        document.frontmatter.extra.insert(
            "site".to_string(),
            mb_core::frontmatter::YamlValue::Scalar(host),
        );
    }
    if !request.tags.is_empty() {
        document.frontmatter.tags = request.tags;
    }
    if let Some(title) = request.title.filter(|value| !value.trim().is_empty()) {
        document.frontmatter.extra.insert(
            "title".to_string(),
            mb_core::frontmatter::YamlValue::Scalar(title),
        );
    }
    if let Some(author) = request.author.filter(|value| !value.trim().is_empty()) {
        document.frontmatter.extra.insert(
            "author".to_string(),
            mb_core::frontmatter::YamlValue::Scalar(author),
        );
    }
    if let Some(template) = request.template {
        document.frontmatter.extra.insert(
            "template".to_string(),
            mb_core::frontmatter::YamlValue::Scalar(template),
        );
    }
    document.frontmatter.extra.insert(
        "clipped".to_string(),
        mb_core::frontmatter::YamlValue::Scalar(unix_seconds().to_string()),
    );
    let body = mb_core::to_markdown(&document);
    match create_clip_in_vault(&state, &slug, &path, generated_path, &body, &headers).await {
        Ok(created) => json_no_store(&ClipResponse {
            path: created.path,
            source: source.unwrap_or_default(),
        }),
        Err(CreateError::Denied) => workspace_denied(),
        Err(CreateError::InvalidName(_) | CreateError::Exists(_)) => clip_denied(),
        // A clip is created from Markdown, never from a history, so `InvalidHistory` cannot
        // arise; it is a save failure if it ever does.
        Err(CreateError::Failed(_) | CreateError::InvalidHistory) => {
            server_error(&Error::Config("clip could not be saved".to_string()))
        }
    }
}

fn clip_path(folder: Option<&str>, title: Option<&str>, source: Option<&reqwest::Url>) -> String {
    let folder = folder.unwrap_or("Clips").trim_matches('/');
    let stem = title
        .filter(|title| !title.trim().is_empty())
        .map_or_else(|| clip_name(source), clip_name_from_text);
    if folder.is_empty() {
        format!("{stem}.md")
    } else {
        format!("{folder}/{stem}.md")
    }
}

fn clip_name(source: Option<&reqwest::Url>) -> String {
    let candidate = source
        .and_then(|url| url.path_segments()?.rfind(|part| !part.is_empty()))
        .or_else(|| source.and_then(reqwest::Url::host_str))
        .unwrap_or("Shared clip");
    clip_name_from_text(candidate)
}

fn clip_name_from_text(value: &str) -> String {
    let name = value
        .chars()
        .take(80)
        .map(|character| {
            if character.is_alphanumeric() || matches!(character, '-' | '_' | ' ') {
                character
            } else {
                '-'
            }
        })
        .collect::<String>();
    let name = name.trim_matches([' ', '-', '_']);
    if name.is_empty() {
        "Shared clip".to_string()
    } else {
        name.to_string()
    }
}

async fn create_clip_in_vault(
    state: &Arc<AppState>,
    slug: &str,
    path: &str,
    generated: bool,
    body: &str,
    headers: &HeaderMap,
) -> Result<crate::create::Created, CreateError> {
    for ordinal in 1..=1_000usize {
        let candidate = if ordinal == 1 || !generated {
            path.to_string()
        } else {
            let stem = path.strip_suffix(".md").unwrap_or(path);
            format!("{stem}-{ordinal}.md")
        };
        match create_in_vault(
            state,
            slug,
            &candidate,
            Initial::Body(body.to_string()),
            headers,
        )
        .await
        {
            Err(CreateError::Exists(_)) if generated => continue,
            result => return result,
        }
    }
    Err(CreateError::Failed("clip name space exhausted".to_string()))
}

fn clip_denied() -> Response {
    (
        StatusCode::BAD_REQUEST,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        r#"{"error":"clip request refused"}"#,
    )
        .into_response()
}

fn clip_rate_limited() -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        r#"{"error":"clip rate limit exceeded"}"#,
    )
        .into_response()
}

/// The authorization and blocking-work half both create entry points share.
async fn create_in_vault(
    state: &Arc<AppState>,
    slug: &str,
    path: &str,
    initial: Initial,
    headers: &HeaderMap,
) -> Result<crate::create::Created, CreateError> {
    let Some(vault) = state.vault(slug) else {
        return Err(CreateError::Denied);
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return Err(CreateError::Denied);
    };
    let Some(user) = state.vault_user(vault.slug(), headers) else {
        return Err(CreateError::Denied);
    };
    let Some(index) = state.indexes.get(&vault) else {
        return Err(CreateError::Failed("no index for this vault".to_string()));
    };
    let worker = Arc::clone(state);
    let slug = vault.slug().clone();
    let path = path.to_string();
    // why: `spawn_blocking`, as `rename` does. This writes a file and then reconciles the
    // index, and doing either on the async runtime's thread stalls every other request.
    let outcome = tokio::task::spawn_blocking(move || {
        let Some(vault) = worker.vault(slug.as_str()) else {
            return Err(CreateError::Denied);
        };
        let create = CreateNote::new(&vault, &access, user, &index);
        match &initial {
            Initial::Default => create.note(&path),
            Initial::Body(body) => create.note_with_body(&path, body),
            Initial::State(state) => create.note_with_state(&path, state),
        }
    })
    .await;
    match outcome {
        Ok(outcome) => outcome,
        Err(error) => Err(CreateError::Failed(error.to_string())),
    }
}

/// A refusal the caller can act on, as JSON — this route's client is script, not a browser.
fn rename_refused(status: StatusCode, message: &str) -> Response {
    let body = serde_json::json!({ "error": message }).to_string();
    (
        status,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

/// `GET /api/v1/vaults/{slug}/tags` — the tag tree with per-node counts (§9.3).
///
/// Enforcement point **E16**. A tag count is a way of asking how many notes exist, so the
/// counts come from the index [`Reader`](mb_index::Reader), built from the live ACL: a tag
/// carried only by notes this user cannot read has no row, and one carried by a readable
/// note and an unreadable one counts the readable note only (§6.5).
///
/// A non-member gets the same empty-handed answer as an unknown vault, rather than an empty
/// tag list that confirms the vault exists.
async fn tag_index(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some((access, user, index)) = vault_query(&state, &slug, &headers) else {
        return workspace_denied();
    };
    let Ok(mut index) = index.lock() else {
        return server_error(&Error::Config("the index lock is poisoned".to_string()));
    };
    let tags = match index
        .reader(&access, &user)
        .and_then(|reader| reader.tags())
    {
        Ok(tags) => tags,
        Err(error) => return server_error(&Error::Config(error.to_string())),
    };
    let body = TagIndexResponse {
        tags: tags
            .into_iter()
            .map(|node| TagEntry {
                tag: node.tag,
                key: node.key,
                notes: node.notes,
            })
            .collect(),
    };
    json_no_store(&body)
}

/// `GET /api/v1/vaults/{slug}/tags/{prefix}` — the readable notes under one tag (§9.3).
///
/// Enforcement point **E16**, and the reason selecting a tag node is a server request rather
/// than a filter over a list the client already has: which notes carry a tag is exactly the
/// kind of question §6.5 answers per user. The prefix names a whole subtree, so `project`
/// answers for `#project/memberberry/spec`.
///
/// **Not a search.** §9.3 says selecting a node searches that prefix, and the search index
/// arrives with M9 (§14.1); until then this lists the notes, which is the part of that
/// promise the index can already keep.
async fn tagged_notes(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, prefix)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some((access, user, index)) = vault_query(&state, &slug, &headers) else {
        return workspace_denied();
    };
    let Ok(mut index) = index.lock() else {
        return server_error(&Error::Config("the index lock is poisoned".to_string()));
    };
    let notes = match index
        .reader(&access, &user)
        .and_then(|reader| reader.tagged(&prefix))
    {
        Ok(notes) => notes,
        Err(error) => return server_error(&Error::Config(error.to_string())),
    };
    let body = TaggedNotesResponse {
        tag: prefix,
        notes: notes
            .into_iter()
            .map(|target| TaggedNote {
                path: target.path,
                title: target.title,
            })
            .collect(),
    };
    json_no_store(&body)
}

/// The ACL, user and index a whole-vault query needs, or `None` if it is denied.
///
/// Membership is checked here rather than per note: a question about a vault's tags (E16)
/// or its shape (E9) has no path to resolve, and without this a non-member would learn the
/// vault exists from an empty answer. The readable set does the rest — a member with access
/// to nothing sees nothing, for the same reason they see no notes.
fn vault_query(
    state: &AppState,
    slug: &str,
    headers: &HeaderMap,
) -> Option<(Arc<mb_core::Access>, Username, Arc<Mutex<mb_index::Index>>)> {
    let vault = state.vault(slug)?;
    let access = state.access_for(vault.slug())?;
    let user = state.vault_user(vault.slug(), headers)?;
    let view = AuthorizedVault::new(&vault, &access, user.clone());
    if !view.has_any_access().unwrap_or(false) {
        return None;
    }
    let index = state.indexes.get(&vault)?;
    Some((access, user, index))
}

/// A JSON body nothing should keep a copy of.
fn json_no_store<T: serde::Serialize>(body: &T) -> Response {
    json_no_store_status(StatusCode::OK, body)
}

fn json_no_store_status<T: serde::Serialize>(status: StatusCode, body: &T) -> Response {
    let body = match serde_json::to_string(body) {
        Ok(body) => body,
        Err(error) => return server_error(&Error::Config(error.to_string())),
    };
    (
        status,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

const MAX_SEARCH_RESULTS: usize = 100;

#[derive(Deserialize)]
struct TasksQuery {
    folder: Option<String>,
    tag: Option<String>,
    priority: Option<String>,
    due_from: Option<String>,
    due_to: Option<String>,
    note: Option<String>,
    sort: Option<String>,
}

#[derive(serde::Serialize)]
struct TasksResponse {
    tasks: Vec<TaskEntry>,
}

#[derive(serde::Serialize)]
struct TaskEntry {
    path: String,
    title: Option<String>,
    block_id: Option<String>,
    text: String,
    due: Option<String>,
    scheduled: Option<String>,
    start: Option<String>,
    created: Option<String>,
    priority: Option<&'static str>,
    ordinal: usize,
}

/// `GET /api/v1/vaults/{slug}/tasks` — open, readable task rows (§10.3).
///
/// Enforcement point **E18**. Membership is established before opening the index, and the
/// task query is a [`mb_index::Reader`] query over `v_tasks`: the source note, its title and
/// every task field are filtered together rather than returning rows to filter afterward.
async fn vault_tasks(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    Query(query): Query<TasksQuery>,
    headers: HeaderMap,
) -> Response {
    let query = match task_query(query) {
        Ok(query) => query,
        Err(message) => return rename_refused(StatusCode::BAD_REQUEST, &message),
    };
    let Some((access, user, index)) = vault_query(&state, &slug, &headers) else {
        return workspace_denied();
    };
    let Ok(mut index) = index.lock() else {
        return server_error(&Error::Config("the index lock is poisoned".to_string()));
    };
    let tasks = match index
        .reader(&access, &user)
        .and_then(|reader| reader.tasks(&query))
    {
        Ok(tasks) => tasks,
        Err(error) => return server_error(&Error::Config(error.to_string())),
    };
    json_no_store(&TasksResponse {
        tasks: tasks
            .into_iter()
            .map(|task| TaskEntry {
                path: task.path,
                title: task.title,
                block_id: task.block_id,
                text: task.text,
                due: task.due,
                scheduled: task.scheduled,
                start: task.start,
                created: task.created,
                priority: task.priority.map(priority_label),
                ordinal: task.ordinal,
            })
            .collect(),
    })
}

fn task_query(query: TasksQuery) -> Result<mb_index::TaskQuery, String> {
    let priority = match query.priority.as_deref() {
        None => None,
        Some("highest") => Some(mb_core::task::Priority::Highest),
        Some("high") => Some(mb_core::task::Priority::High),
        Some("medium") => Some(mb_core::task::Priority::Medium),
        Some("low") => Some(mb_core::task::Priority::Low),
        Some("lowest") => Some(mb_core::task::Priority::Lowest),
        Some(_) => return Err("priority must be highest, high, medium, low or lowest".to_string()),
    };
    let due_from = parse_task_date(query.due_from.as_deref(), "due_from")?;
    let due_to = parse_task_date(query.due_to.as_deref(), "due_to")?;
    if due_from.zip(due_to).is_some_and(|(from, to)| from > to) {
        return Err("due_from must not be after due_to".to_string());
    }
    let sort = match query.sort.as_deref().unwrap_or("due") {
        "due" => mb_index::TaskSort::Due,
        "priority" => mb_index::TaskSort::Priority,
        "created" => mb_index::TaskSort::Created,
        "path" => mb_index::TaskSort::Path,
        _ => return Err("sort must be due, priority, created or path".to_string()),
    };
    Ok(mb_index::TaskQuery {
        folder: query.folder,
        tag: query.tag,
        priority,
        due_from,
        due_to,
        note: query.note,
        sort,
    })
}

fn parse_task_date(
    value: Option<&str>,
    field: &str,
) -> Result<Option<mb_core::task::Date>, String> {
    match value {
        None => Ok(None),
        Some(value) => mb_core::task::Date::parse(value)
            .map(Some)
            .ok_or_else(|| format!("{field} must be a YYYY-MM-DD date")),
    }
}

const fn priority_label(priority: mb_core::task::Priority) -> &'static str {
    match priority {
        mb_core::task::Priority::Highest => "highest",
        mb_core::task::Priority::High => "high",
        mb_core::task::Priority::Medium => "medium",
        mb_core::task::Priority::Low => "low",
        mb_core::task::Priority::Lowest => "lowest",
    }
}

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
    #[serde(default = "default_search_limit")]
    limit: usize,
}

const fn default_search_limit() -> usize {
    20
}

#[derive(serde::Serialize)]
struct SearchResponse {
    hits: Vec<SearchEntry>,
}

#[derive(serde::Serialize)]
struct SearchEntry {
    path: String,
    title: Option<String>,
    context: String,
    score: f32,
}

/// One segment in a reader's current offline-search manifest (§14.2, E6).
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SearchSegmentManifestEntry {
    zone_id: String,
    acl_hash: String,
    content_hash: String,
}

/// The complete permission-filtered offline-search manifest.
#[derive(serde::Serialize)]
struct SearchSegmentManifest {
    segments: Vec<SearchSegmentManifestEntry>,
}

#[derive(Deserialize)]
struct SearchSegmentQuery {
    acl_hash: String,
}

/// `GET /api/v1/vaults/{slug}/search/segments` — current permitted compact zones (E6).
///
/// This is a manifest, deliberately not an archive. The browser must first remove every
/// stored zone absent from this list, then fetch the individual bytes. The bytes endpoint
/// repeats the live authorization and epoch check so a policy change between these requests
/// cannot turn a stale manifest into a disclosure.
async fn search_segments(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some((access, user, index)) = vault_query(&state, &slug, &headers) else {
        return workspace_denied();
    };
    let Ok(mut index) = index.lock() else {
        return server_error(&Error::Config("the index lock is poisoned".to_string()));
    };
    let reader = match index.reader(&access, &user) {
        Ok(reader) => reader,
        Err(error) => return server_error(&Error::Config(error.to_string())),
    };
    json_no_store(&SearchSegmentManifest {
        segments: reader
            .client_segments()
            .into_iter()
            .map(|segment| SearchSegmentManifestEntry {
                zone_id: segment.zone_id,
                acl_hash: segment.acl_hash,
                content_hash: format!("{:x}", sha2::Sha256::digest(&segment.bytes)),
            })
            .collect(),
    })
}

/// `GET /api/v1/vaults/{slug}/search/segments/{zone}?acl_hash=…` — one compact zone (E6).
///
/// Enforcement point **E6**. The expected ACL hash is part of the request so a manifest
/// captured before a revocation cannot retrieve a replacement epoch under the old identity.
async fn search_segment(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, zone_id)): AxumPath<(String, String)>,
    Query(query): Query<SearchSegmentQuery>,
    headers: HeaderMap,
) -> Response {
    let Some((access, user, index)) = vault_query(&state, &slug, &headers) else {
        return workspace_denied();
    };
    let Ok(mut index) = index.lock() else {
        return server_error(&Error::Config("the index lock is poisoned".to_string()));
    };
    let segment = match index.reader(&access, &user) {
        Ok(reader) => reader
            .client_segments()
            .into_iter()
            .find(|segment| segment.zone_id == zone_id && segment.acl_hash == query.acl_hash),
        Err(error) => return server_error(&Error::Config(error.to_string())),
    };
    let Some(segment) = segment else {
        return workspace_denied();
    };
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                "application/vnd.memberberry.search-index;version=1",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        segment.bytes,
    )
        .into_response()
}

/// `GET /api/v1/vaults/{slug}/search?q=…` — server-side Tantivy search (§14.1).
///
/// Enforcement point **E5**. Membership is established before the index is opened, then
/// [`mb_index::Reader::search`] intersects the Tantivy query with the live readable set as
/// a required term query. No result is fetched and filtered after authorization.
async fn search_notes(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    Query(query): Query<SearchQuery>,
    headers: HeaderMap,
) -> Response {
    let Some((access, user, index)) = vault_query(&state, &slug, &headers) else {
        return workspace_denied();
    };
    let Ok(mut index) = index.lock() else {
        return server_error(&Error::Config("the index lock is poisoned".to_string()));
    };
    let hits = match index
        .reader(&access, &user)
        .and_then(|reader| reader.search(&query.q, query.limit.min(MAX_SEARCH_RESULTS)))
    {
        Ok(hits) => hits,
        Err(mb_index::Error::Query(error)) => {
            return rename_refused(StatusCode::BAD_REQUEST, &error.to_string());
        }
        Err(error) => return server_error(&Error::Config(error.to_string())),
    };
    json_no_store(&SearchResponse {
        hits: hits
            .into_iter()
            .map(|hit| SearchEntry {
                path: hit.path,
                title: hit.title,
                context: hit.context,
                score: hit.score,
            })
            .collect(),
    })
}

fn entry_of(link: mb_index::Backlink) -> BacklinkEntry {
    let (anchor_kind, anchor) = match link.anchor {
        None => ("none", None),
        Some(mb_core::model::Anchor::Heading(heading)) => ("heading", Some(heading)),
        Some(mb_core::model::Anchor::Block(block)) => ("block", Some(block)),
    };
    BacklinkEntry {
        context: link.context,
        source_block: link.source_block,
        embed: link.embed,
        anchor_kind,
        anchor,
        target_raw: link.target_raw,
    }
}

/// `GET /api/v1/vaults/{slug}/bookmarks` — this user's bookmarked notes (§8.2).
///
/// Enforcement point E15, with a filter the workspace layout does not have: the stored list is
/// read through the authorized vault, so a note whose access was revoked since it was
/// bookmarked leaves the sidebar rather than sitting there as a name the user may no longer
/// see (§6.5). A bookmark list survives for months across ACL changes, which is why it is
/// worth filtering where a short-lived pane layout is not.
async fn bookmarks_load(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some(allowed) = authorize_bookmarks(&state, &slug, &headers) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&allowed.vault, &allowed.access, &headers) else {
        return workspace_denied();
    };
    let readable: Vec<String> = allowed
        .store
        .load(&allowed.user, allowed.vault.slug())
        .into_iter()
        .filter(|path| view.resolve(path).is_ok())
        .collect();

    match serde_json::to_string(&readable) {
        Ok(body) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            body,
        )
            .into_response(),
        Err(error) => server_error(&Error::Config(error.to_string())),
    }
}

/// `PUT /api/v1/vaults/{slug}/bookmarks` — replace this user's bookmarks.
///
/// A path the caller cannot read is refused rather than stored. Otherwise the list becomes a
/// way to record that a note exists, which is the thing §6.5 forbids — and one that would be
/// handed back the moment access was granted.
async fn bookmarks_save(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let Some(allowed) = authorize_bookmarks(&state, &slug, &headers) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&allowed.vault, &allowed.access, &headers) else {
        return workspace_denied();
    };
    let Ok(paths) = serde_json::from_str::<Vec<String>>(&body) else {
        return workspace_denied();
    };
    if paths.iter().any(|path| view.resolve(path).is_err()) {
        return workspace_denied();
    }
    match allowed
        .store
        .save(&allowed.user, allowed.vault.slug(), &paths)
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => workspace_denied(),
    }
}

/// What a bookmark request is allowed to touch.
///
/// The ACL is handed back as the `Arc` rather than as an [`AuthorizedVault`]: the view borrows
/// the policy, so building it here would mean returning a reference to a local. The caller
/// constructs the view from `access`, which keeps the borrow where its owner is.
struct BookmarkAccess<'a> {
    user: Username,
    vault: Arc<Vault>,
    access: Arc<mb_core::Access>,
    store: BookmarkStore<'a>,
}

/// Resolves a bookmark request, or `None` if it is denied (E15).
fn authorize_bookmarks<'a>(
    state: &'a AppState,
    slug: &str,
    headers: &HeaderMap,
) -> Option<BookmarkAccess<'a>> {
    let data_dir = state.data_dir.as_deref()?;
    let vault = state.vault(slug)?;
    let access = state.access_for(vault.slug())?;
    let view = state.authorized_vault(&vault, &access, headers)?;
    if !view.has_any_access().unwrap_or(false) {
        return None;
    }
    let user = state.vault_user(vault.slug(), headers)?;
    Some(BookmarkAccess {
        user,
        vault,
        access,
        store: BookmarkStore::new(data_dir),
    })
}

/// `GET /api/v1/vaults/{slug}/workspace/{device}` — this user's saved layout (§8.1).
async fn workspace_load(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, device)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some((user, device, store)) = authorize_workspace(&state, &slug, &device, &headers) else {
        return workspace_denied();
    };
    match store.load(&user, &device) {
        // why: `204`, not `404`. A device that has never saved a layout is the *normal* first
        // visit, and answering it with an error made every fresh page load log a 404 in the
        // console — noise that trains everyone to ignore the one that matters.
        //
        // This does distinguish "member with nothing saved" from "not a member", and that is
        // fine: a caller already knows which vaults they are a member of, because `/` lists
        // them. §6.5 protects what someone cannot see, and this tells them nothing new.
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        // A layout that cannot be read is treated as absent for the same reason: the client's
        // answer to both is to open a fresh workspace.
        Err(_) => StatusCode::NO_CONTENT.into_response(),
        Ok(Some(layout)) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/json"),
                // A layout names notes. Nothing should keep a copy of it.
                (header::CACHE_CONTROL, "no-store"),
            ],
            layout,
        )
            .into_response(),
    }
}

/// `PUT /api/v1/vaults/{slug}/workspace/{device}` — replace this user's saved layout.
async fn workspace_save(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, device)): AxumPath<(String, String)>,
    headers: HeaderMap,
    layout: String,
) -> Response {
    let Some((user, device, store)) = authorize_workspace(&state, &slug, &device, &headers) else {
        return workspace_denied();
    };
    match store.save(&user, &device, &layout) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        // Oversized or unparseable. Neutral, like every other refusal on this route.
        Err(_) => workspace_denied(),
    }
}

/// A note URL's path with the `.md` a short URL leaves off (`Hello` → `Hello.md`).
fn with_note_extension(note: &str) -> String {
    if note.ends_with(".md") {
        note.to_owned()
    } else {
        format!("{note}.md")
    }
}

async fn note(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, note)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return not_found().await;
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return not_found().await;
    };
    let Some(view) = state.authorized_vault(&vault, &access, &headers) else {
        return not_found().await;
    };
    // A server vault's notes are mostly not on this device (§7.6.10): the workspace opens
    // the note over the forwarded routes, or says it is online only.
    if state.server_vault(vault.slug().as_str()).is_some() {
        // why: the client opens the note's sync room by the name the page gives it, and the
        // server admits only a note's path (`Hello.md`), not the URL's short spelling
        // (`Hello`). A downloaded note resolves on disk; otherwise the URL names a note by
        // its path without the extension.
        let path = view
            .identity(&note)
            .unwrap_or_else(|_| with_note_extension(&note));
        if let Some(response) = workspace_page(&state, &vault, &headers, &path) {
            return response;
        }
    }
    let Ok(source) = view.read(&note) else {
        return not_found().await;
    };
    if let Some(response) = workspace_page(&state, &vault, &headers, &note) {
        return response;
    }
    let doc = mb_core::parse(&source);
    let title = mb_core::extract::title(&doc).unwrap_or_else(|| note.clone());
    let prefix = format!("/v/{}/", vault.slug());
    let rendered = mb_core::html::document(
        &doc,
        &Urls {
            note: &prefix,
            media: &prefix,
            wikilinks: true,
            embeds: true,
        },
    );

    let mut body = String::new();
    body.push_str("<p class=\"mb-breadcrumb\"><a href=\"/v/");
    push_escaped_attr(&mut body, vault.slug().as_str());
    body.push_str("\">");
    push_escaped_text(&mut body, vault.name());
    body.push_str("</a></p>\n<article class=\"mb-note\">\n");
    body.push_str(&rendered);
    body.push_str("</article>");
    page(&title, &body).into_response()
}

#[derive(Deserialize, Default)]
struct PublicShareForm {
    password: Option<String>,
}

/// `GET /s/{token}` — the anonymous, read-only share entry point (§17.2).
async fn public_share(
    State(state): State<Arc<AppState>>,
    AxumPath(token): AxumPath<String>,
    peer: PeerIp,
) -> Response {
    render_public_share(&state, &token, None, peer.0).await
}

/// Password submission for a public share. The token stays in the URL and never enters the
/// response body, which also keeps compressed responses outside the BREACH threat shape.
async fn public_share_post(
    State(state): State<Arc<AppState>>,
    AxumPath(token): AxumPath<String>,
    peer: PeerIp,
    Form(form): Form<PublicShareForm>,
) -> Response {
    render_public_share(&state, &token, form.password.as_deref(), peer.0).await
}

async fn render_public_share(
    state: &AppState,
    raw_token: &str,
    password: Option<&str>,
    peer: Option<IpAddr>,
) -> Response {
    if !state.allow_share_ip(peer) {
        return share_rate_limited();
    }
    let Some(token) = mb_auth::ShareToken::from_secret(raw_token) else {
        return public_share_denied();
    };
    if !state.allow_share_token(&token) {
        return share_rate_limited();
    }
    let link = match state.security.auth.lock() {
        Ok(auth) => match auth.authenticate_share_link(&token, password) {
            Ok(Some(link)) => link,
            Ok(None) => {
                let requires_password = auth.share_link_requires_password(&token).ok().flatten();
                return match (requires_password, password.is_some()) {
                    (Some(true), false) => public_share_password_or_denied(),
                    _ => public_share_denied(),
                };
            }
            Err(error) => return server_error(&Error::Auth(error.to_string())),
        },
        Err(_) => return server_error(&Error::Auth("authentication lock poisoned".to_string())),
    };
    let Some(vault) = state.vault(&link.scope.vault_slug) else {
        return public_share_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return public_share_denied();
    };
    let Ok(creator) = state
        .security
        .auth
        .lock()
        .map_err(|_| ())
        .and_then(|auth| auth.user_by_id(link.scope.created_by).map_err(|_| ()))
    else {
        return public_share_denied();
    };
    let Some(creator) = creator.filter(|user| !user.disabled) else {
        return public_share_denied();
    };
    let Ok(creator_name) = Username::parse(&creator.username) else {
        return public_share_denied();
    };
    let view = AuthorizedVault::new(&vault, &access, creator_name.clone());
    let Ok(source) = view.read(&link.scope.note_path) else {
        return public_share_denied();
    };
    let doc = mb_core::parse(&source);
    let title = mb_core::extract::title(&doc).unwrap_or_else(|| link.scope.note_path.clone());
    let media_scope = token.media_scope();
    let media_prefix = format!("/s/media/{media_scope}/");
    let mut options = PublicRenderOptions {
        include_embeds: link.scope.include_embeds,
        media_prefix: &media_prefix,
        stack: &mut vec![link.scope.note_path.clone()],
    };
    let rendered = render_public_document(
        state,
        &vault,
        &access,
        &creator_name,
        &link.scope.note_path,
        &doc,
        &mut options,
    );
    let mut body = String::from("<article class=\"mb-note\">");
    body.push_str(&rendered);
    body.push_str("</article>");
    let recorded = state
        .security
        .auth
        .lock()
        .ok()
        .and_then(|auth| auth.record_share_link_access(&token).ok());
    if recorded != Some(true) {
        return public_share_denied();
    }
    if let Err(error) = state.audit_share(
        None,
        Some(vault.slug().as_str()),
        &link.scope.note_path,
        AuditResult::Success,
        peer,
    ) {
        return server_error(&error);
    }
    let mut response = page_with(PagePolicy::PublicContent, &title, &body).into_response();
    let share_cookie = state
        .security
        .auth
        .lock()
        .ok()
        .and_then(|auth| auth.signed_share_cookie(&token).ok());
    if let Some(share_cookie) = share_cookie
        && let Ok(value) = HeaderValue::from_str(&format!(
            "mb_share_{media_scope}={share_cookie}; Path=/s/media/{media_scope}; HttpOnly; SameSite=Lax"
        ))
    {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response.headers_mut().insert(
        HeaderName::from_static("x-robots-tag"),
        HeaderValue::from_static("noindex, nofollow, noarchive"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

struct PublicRenderOptions<'a> {
    include_embeds: bool,
    media_prefix: &'a str,
    stack: &'a mut Vec<String>,
}

fn render_public_document(
    state: &AppState,
    vault: &Vault,
    access: &mb_core::Access,
    creator: &Username,
    source_path: &str,
    doc: &mb_core::model::Document,
    options: &mut PublicRenderOptions<'_>,
) -> String {
    let mut rendered = mb_core::html::document(
        doc,
        &Urls {
            note: "",
            media: options.media_prefix,
            wikilinks: false,
            embeds: options.include_embeds,
        },
    );
    if !options.include_embeds {
        return rendered;
    }
    let links = mb_core::extract(doc).links;
    let mut search_from = 0;
    for link in links.into_iter().filter(|link| link.embed) {
        let Some(start) = rendered[search_from..].find("<a class=\"mb-embed\"") else {
            break;
        };
        let start = search_from + start;
        let Some(end_offset) = rendered[start..].find("</a>") else {
            break;
        };
        let end = start + end_offset + "</a>".len();
        let label = link.alias.as_deref().unwrap_or(&link.target);
        let replacement = public_embed(state, vault, access, creator, source_path, &link, options)
            .unwrap_or_else(|| {
                let mut text = String::new();
                mb_core::html::escape_text(label, &mut text);
                text
            });
        rendered.replace_range(start..end, &replacement);
        search_from = start + replacement.len();
    }
    rendered
}

fn public_embed(
    state: &AppState,
    vault: &Vault,
    access: &mb_core::Access,
    creator: &Username,
    source_path: &str,
    link: &mb_core::extract::LinkRef,
    options: &mut PublicRenderOptions<'_>,
) -> Option<String> {
    if options.stack.len() >= 8 {
        return None;
    }
    let (target_path, doc) =
        public_embed_document(state, vault, access, creator, source_path, link)?;
    if options.stack.contains(&target_path) {
        return None;
    }
    options.stack.push(target_path.clone());
    let output = render_public_document(state, vault, access, creator, &target_path, &doc, options);
    options.stack.pop();
    Some(format!("<div class=\"mb-embed-content\">{output}</div>"))
}

fn public_embed_document(
    state: &AppState,
    vault: &Vault,
    access: &mb_core::Access,
    creator: &Username,
    source_path: &str,
    link: &mb_core::extract::LinkRef,
) -> Option<(String, mb_core::model::Document)> {
    let index = state.indexes.get(vault)?;
    let target = index
        .lock()
        .ok()?
        .reader(access, creator)
        .ok()?
        .resolve(source_path, &link.target)
        .ok()??;
    let view = AuthorizedVault::new(vault, access, creator.clone());
    let source = view.read(&target.path).ok()?;
    let doc = mb_core::parse(&source);
    let blocks = mb_core::transclude::slice(&doc, link.anchor.as_ref())?;
    Some((target.path, mb_core::model::Document::new(blocks)))
}

struct PublicMediaAuthorization<'a> {
    state: &'a AppState,
    vault: &'a Vault,
    access: &'a mb_core::Access,
    creator: &'a Username,
    include_embeds: bool,
    media: &'a str,
    stack: Vec<String>,
}

impl PublicMediaAuthorization<'_> {
    fn document_references(&mut self, source_path: &str, doc: &mb_core::model::Document) -> bool {
        let facts = mb_core::extract(doc);
        if facts
            .media_refs
            .iter()
            .any(|reference| reference.path == self.media)
        {
            return true;
        }
        if !self.include_embeds || self.stack.len() >= 8 {
            return false;
        }
        facts
            .links
            .into_iter()
            .filter(|link| link.embed)
            .any(|link| {
                let Some((target_path, embedded)) = public_embed_document(
                    self.state,
                    self.vault,
                    self.access,
                    self.creator,
                    source_path,
                    &link,
                ) else {
                    return false;
                };
                if self.stack.contains(&target_path) {
                    return false;
                }
                self.stack.push(target_path.clone());
                let references = self.document_references(&target_path, &embedded);
                self.stack.pop();
                references
            })
    }
}

fn public_share_denied() -> Response {
    let mut response = (
        StatusCode::NOT_FOUND,
        [(HeaderName::from_static("x-robots-tag"), "noindex")],
        page_with(
            PagePolicy::PublicContent,
            "Not found",
            "<p class=\"mb-empty\">This link is unavailable.</p>",
        ),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn share_rate_limited() -> Response {
    let mut response = (
        StatusCode::TOO_MANY_REQUESTS,
        page_with(
            PagePolicy::PublicContent,
            "Temporarily unavailable",
            "<p class=\"mb-empty\">This link is temporarily unavailable.</p>",
        ),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
    response.headers_mut().insert(
        HeaderName::from_static("x-robots-tag"),
        HeaderValue::from_static("noindex, nofollow, noarchive"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn public_share_password_or_denied() -> Response {
    let body = "<p class=\"mb-empty\">This link requires a password.</p>\
        <form method=\"post\"><label>Password <input name=\"password\" type=\"password\" \
        autocomplete=\"current-password\" required /></label><button type=\"submit\">Open</button></form>";
    let mut response =
        page_with(PagePolicy::PublicPassword, "Password required", body).into_response();
    response.headers_mut().insert(
        HeaderName::from_static("x-robots-tag"),
        HeaderValue::from_static("noindex"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Serves media referenced by a successfully opened public share, through a token-scoped path.
async fn public_share_media(
    State(state): State<Arc<AppState>>,
    AxumPath((media_scope, media)): AxumPath<(String, String)>,
    headers: HeaderMap,
    peer: PeerIp,
) -> Response {
    if !state.allow_share_ip(peer.0) {
        return share_rate_limited();
    }
    let Some(cookie) = share_cookie(&headers, &media_scope) else {
        return public_share_denied();
    };
    let link = match state.security.auth.lock() {
        Ok(auth) => auth.authenticate_share_cookie(cookie).ok().flatten(),
        Err(_) => None,
    };
    let Some(link) = link else {
        return public_share_denied();
    };
    if link.token.media_scope() != media_scope || !state.allow_share_token(&link.token) {
        return public_share_denied();
    }
    let Some(vault) = state.vault(&link.scope.vault_slug) else {
        return public_share_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return public_share_denied();
    };
    let Ok(creator) = state
        .security
        .auth
        .lock()
        .map_err(|_| ())
        .and_then(|auth| auth.user_by_id(link.scope.created_by).map_err(|_| ()))
    else {
        return public_share_denied();
    };
    let Some(creator) = creator.filter(|user| !user.disabled) else {
        return public_share_denied();
    };
    let Ok(creator_name) = Username::parse(&creator.username) else {
        return public_share_denied();
    };
    let view = AuthorizedVault::new(&vault, &access, creator_name.clone());
    let Ok(source) = view.read(&link.scope.note_path) else {
        return public_share_denied();
    };
    let doc = mb_core::parse(&source);
    let referenced = PublicMediaAuthorization {
        state: &state,
        vault: &vault,
        access: &access,
        creator: &creator_name,
        include_embeds: link.scope.include_embeds,
        media: &media,
        stack: vec![link.scope.note_path.clone()],
    }
    .document_references(&link.scope.note_path, &doc);
    if !referenced {
        return public_share_denied();
    }
    let Ok(store) = crate::media::Store::new(&vault) else {
        return public_share_denied();
    };
    let Ok(bytes) = store.get(&media).await else {
        return public_share_denied();
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, media_content_type(&media)),
            (header::CACHE_CONTROL, "private, no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (HeaderName::from_static("x-robots-tag"), "noindex"),
        ],
        bytes,
    )
        .into_response()
}

/// Serves a media object only when a readable note references its exact path (E11).
///
/// The local store validates containment independently of this permission check. The order is
/// intentional: a missing index or unreadable reference is the same neutral 404 as a missing
/// object, so hashes and object existence cannot be used to probe private notes.
async fn media(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, media)): AxumPath<(String, String)>,
    Query(query): Query<MediaQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return not_found().await;
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return not_found().await;
    };
    let Some(user) = state.vault_user(vault.slug(), &headers) else {
        return not_found().await;
    };
    let Some(index) = state.indexes.get(&vault) else {
        return not_found().await;
    };
    let referenced = match index.lock() {
        Ok(mut index) => index
            .reader(&access, &user)
            .and_then(|reader| reader.references_media(&media))
            .unwrap_or(false),
        Err(_) => false,
    };
    let staged = state.media_uploads.lock().is_ok_and(|mut uploads| {
        let now = std::time::Instant::now();
        uploads.retain(|_, expires| *expires > now);
        uploads.contains_key(&(vault.slug().clone(), user.clone(), media.clone()))
    });
    let permitted = referenced || staged;
    if !permitted {
        return not_found().await;
    }
    let object_path = if query.original == Some(true) {
        match crate::media::original_for(&vault, &media) {
            Ok(Some(original)) => original,
            Ok(None) => media.clone(),
            Err(_) => return not_found().await,
        }
    } else {
        media.clone()
    };
    let Ok(store) = crate::media::Store::new(&vault) else {
        return not_found().await;
    };
    let Ok(bytes) = store.get(&object_path).await else {
        return not_found().await;
    };
    let (bytes, content_type) = match query.thumbnail {
        Some(maximum) => match crate::media::thumbnail(&bytes, maximum) {
            Ok(thumbnail) => (thumbnail, "image/webp"),
            Err(_) => return not_found().await,
        },
        None => (bytes, media_content_type(&object_path)),
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "private, no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        bytes,
    )
        .into_response()
}

/// `GET /api/v1/vaults/{slug}/drawings/{drawing}` — one authorized Excalidraw scene.
async fn drawing(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, drawing)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let relative = format!("drawings/{drawing}");
    if !is_excalidraw_path(&relative) {
        return workspace_denied();
    }
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&vault, &access, &headers) else {
        return workspace_denied();
    };
    let Ok(path) = view.resolve(&relative) else {
        return workspace_denied();
    };
    match crate::drawings::read(&path) {
        Ok(drawing) => json_no_store(&drawing),
        Err(crate::drawings::Error::Io(_)) => workspace_denied(),
        Err(error) => drawing_bad_request(&error),
    }
}

/// `PUT /api/v1/vaults/{slug}/drawings/{drawing}` — replace one scene source.
async fn drawing_save(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, drawing)): AxumPath<(String, String)>,
    headers: HeaderMap,
    Json(request): Json<crate::drawings::SaveDrawing>,
) -> Response {
    let relative = format!("drawings/{drawing}");
    if !is_excalidraw_path(&relative) {
        return workspace_denied();
    }
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(user) = state.vault_user(vault.slug(), &headers) else {
        return workspace_denied();
    };
    let view = AuthorizedVault::new(&vault, &access, user);
    if let Some(base) = request.base.as_deref() {
        let Ok(current_path) = view.resolve(&relative) else {
            return drawing_conflict();
        };
        let Ok(current) = std::fs::read_to_string(current_path) else {
            return drawing_conflict();
        };
        if crate::drawings::revision(&current) != base {
            return drawing_conflict();
        }
    }
    let Ok(path) = view.write_path(&relative) else {
        return workspace_denied();
    };
    match crate::drawings::write(&path, request.markdown) {
        Ok(drawing) => json_no_store(&drawing),
        Err(error) => drawing_bad_request(&error),
    }
}

/// `PUT /api/v1/vaults/{slug}/drawing-exports/{drawing}` — stores derived previews.
async fn drawing_exports(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, drawing)): AxumPath<(String, String)>,
    headers: HeaderMap,
    Json(exports): Json<crate::drawings::SaveExports>,
) -> Response {
    let relative = format!("drawings/{drawing}");
    if !is_excalidraw_path(&relative) {
        return workspace_denied();
    }
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&vault, &access, &headers) else {
        return workspace_denied();
    };
    let Ok(path) = view.resolve(&relative) else {
        return workspace_denied();
    };
    if let Some(base) = exports.base.as_deref() {
        let Ok(current) = std::fs::read_to_string(&path) else {
            return drawing_conflict();
        };
        if crate::drawings::revision(&current) != base {
            return drawing_conflict();
        }
    }
    match crate::drawings::write_exports(&path, exports) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => drawing_bad_request(&error),
    }
}

fn is_excalidraw_path(path: &str) -> bool {
    path.starts_with("drawings/") && path.ends_with(".excalidraw.md")
}

fn drawing_bad_request(error: &crate::drawings::Error) -> Response {
    (
        StatusCode::BAD_REQUEST,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "error": error.to_string() }).to_string(),
    )
        .into_response()
}

fn drawing_conflict() -> Response {
    (
        StatusCode::CONFLICT,
        [(header::CONTENT_TYPE, "application/json")],
        r#"{"error":"drawing changed; reload before saving"}"#,
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
struct MediaQuery {
    thumbnail: Option<u32>,
    original: Option<bool>,
}

/// Uploads one local media object and returns its content-addressed path.
///
/// Uploading does not grant read access: until a readable note references the returned path,
/// the GET route still answers with the neutral 404 required by E11. The filename is metadata
/// only; its extension chooses the display type and the bytes choose the identity.
async fn media_upload(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(vault) = state.vault(&slug) else {
        return workspace_denied();
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return workspace_denied();
    };
    let Some(user) = state.vault_user(vault.slug(), &headers) else {
        return workspace_denied();
    };
    let Some(view) = state.authorized_vault(&vault, &access, &headers) else {
        return workspace_denied();
    };
    if !view.has_any_write_access().unwrap_or(false) {
        return workspace_denied();
    }
    if body.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"error":"empty media"}"#,
        )
            .into_response();
    }
    let Some(filename) = headers
        .get("x-memberberry-filename")
        .and_then(|value| value.to_str().ok())
    else {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"error":"filename required"}"#,
        )
            .into_response();
    };
    let Some(extension) = filename
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, extension)| extension)
    else {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"error":"filename extension required"}"#,
        )
            .into_response();
    };
    let Some(extension) = crate::media::upload_extension(&body, extension) else {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"error":"media bytes and extension must be PNG, JPEG, GIF, WebP, or PDF"}"#,
        )
            .into_response();
    };
    let store = match crate::media::Store::new(&vault) {
        Ok(store) => store,
        Err(error) => return server_error(&error),
    };
    let path = match store.put(&body, extension).await {
        Ok(path) => path,
        Err(Error::NotFound) => {
            return (
                StatusCode::BAD_REQUEST,
                [(header::CONTENT_TYPE, "application/json")],
                r#"{"error":"invalid filename extension"}"#,
            )
                .into_response();
        }
        Err(error) => return server_error(&error),
    };
    if let Some(source) = headers
        .get("x-memberberry-source")
        .and_then(|value| value.to_str().ok())
    {
        let source_referenced = state.indexes.get(&vault).is_some_and(|index| {
            index.lock().is_ok_and(|mut index| {
                index
                    .reader(&access, &user)
                    .and_then(|reader| reader.references_media(source))
                    .unwrap_or(false)
            })
        });
        let source_staged = state.staged_media(vault.slug(), &user, source);
        if !source_referenced && !source_staged {
            return (
                StatusCode::BAD_REQUEST,
                [(header::CONTENT_TYPE, "application/json")],
                r#"{"error":"invalid source media"}"#,
            )
                .into_response();
        }
        let original = match crate::media::original_for(&vault, source) {
            Ok(Some(original)) => original,
            Ok(None) => source.to_string(),
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    [(header::CONTENT_TYPE, "application/json")],
                    r#"{"error":"invalid source media"}"#,
                )
                    .into_response();
            }
        };
        let Ok(_guard) = state.media_manifest.lock() else {
            return server_error(&Error::MediaStore(
                "media manifest lock poisoned".to_string(),
            ));
        };
        if let Err(error) = crate::media::retain_original(&vault, &path, &original) {
            return server_error(&error);
        }
    }
    if let Some(original) = headers
        .get("x-memberberry-original")
        .and_then(|value| value.to_str().ok())
    {
        let staged = state.media_uploads.lock().is_ok_and(|mut uploads| {
            let now = std::time::Instant::now();
            uploads.retain(|_, expires| *expires > now);
            uploads.contains_key(&(vault.slug().clone(), user.clone(), original.to_string()))
        });
        if !staged {
            return (
                StatusCode::BAD_REQUEST,
                [(header::CONTENT_TYPE, "application/json")],
                r#"{"error":"invalid original media"}"#,
            )
                .into_response();
        }
        let Ok(_guard) = state.media_manifest.lock() else {
            return server_error(&Error::MediaStore(
                "media manifest lock poisoned".to_string(),
            ));
        };
        if let Err(error) = crate::media::retain_original(&vault, &path, original) {
            return server_error(&error);
        }
    }
    let Ok(mut uploads) = state.media_uploads.lock() else {
        return server_error(&Error::MediaStore(
            "media upload grant lock poisoned".to_string(),
        ));
    };
    uploads.insert(
        (vault.slug().clone(), user, path.clone()),
        std::time::Instant::now() + MEDIA_UPLOAD_GRANT,
    );
    let body = match serde_json::to_string(&serde_json::json!({ "path": path })) {
        Ok(body) => body,
        Err(error) => return server_error(&Error::Config(error.to_string())),
    };
    (
        StatusCode::CREATED,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

fn media_content_type(path: &str) -> &'static str {
    match path
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "avif" => "image/avif",
        "gif" => "image/gif",
        "jpeg" | "jpg" => "image/jpeg",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "webp" => "image/webp",
        _ => "application/octet-stream",
    }
}

#[derive(Deserialize)]
struct EmbedQuery {
    /// The note the reference was written in. Only breaks a name collision (§4.3), and is
    /// itself permission-checked: a caller cannot resolve *from* a note they cannot read.
    from: String,
    /// `none`, `heading` or `block` — the `anchor_kind` of the wikilink node (§9.1).
    #[serde(default)]
    anchor_kind: String,
    /// The heading text or `^block-id`, with no leading caret.
    #[serde(default)]
    anchor: String,
}

#[derive(serde::Serialize)]
struct EmbedResponse {
    /// The canonical identity the reference resolved to, so the client can compare it
    /// against the notes already on its resolution stack and stop a cycle (§9.2).
    note: String,
    title: Option<String>,
    /// The slice, as an HTML fragment. Empty when `found` is false.
    html: String,
    /// Whether the anchor named anything. A readable note with no such heading is **not**
    /// a permission boundary, so it does not have to be blurred into one — but it is also
    /// not an empty note, and reporting it as one would be a claim nobody checked (§9.5).
    found: bool,
}

/// `GET /api/v1/vaults/{slug}/embed/{target}` — the content one `![[…]]` stands for (§9.2).
///
/// Enforcement point **E7**, and the same three filters as [`note_backlinks`] with one
/// addition. `authorized_vault` establishes membership (E1); the index
/// [`Reader`](mb_index::Reader) resolves the reference against this user's readable set, so
/// an unreadable target is not a candidate (E9); and the *read* goes back through
/// `AuthorizedVault`, which re-checks the resolved path before touching the file — the
/// index says which note, never that it may be read.
///
/// **Absent and unreadable are one answer.** A target that resolves to nothing and one the
/// caller may not read both get the empty-handed `workspace_denied`, because "no such note"
/// and "not for you" are distinguishable states and §6.5 does not allow them to be. That is
/// also why the client cannot offer to create a missing embed target: it is not told which
/// of the two it is looking at.
///
/// The recursion is deliberately *not* here. This route answers for one reference, and the
/// client mounts one embed inside another — so §9.2's resolution stack lives with the thing
/// that recurses, and this route cannot be made to loop by a crafted note.
async fn note_embed(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, target)): AxumPath<(String, String)>,
    Query(query): Query<EmbedQuery>,
    headers: HeaderMap,
) -> Response {
    let anchor = match anchor_from(&query.anchor_kind, &query.anchor) {
        Ok(anchor) => anchor,
        Err(()) => return workspace_denied(),
    };
    let (vault, resolved, source) =
        match resolve_reference(&state, &slug, &target, &query.from, &headers) {
            Ok(resolution) => resolution,
            Err(response) => return *response,
        };
    let prefix = format!("/v/{}/", vault.slug());
    let urls = Urls {
        note: &prefix,
        media: &prefix,
        wikilinks: true,
        embeds: true,
    };
    let doc = mb_core::parse(&source);
    let slice = mb_core::transclude::slice(&doc, anchor.as_ref());
    let found = slice.is_some();
    let html = slice
        .map(|blocks| mb_core::html::document(&mb_core::model::Document::new(blocks), &urls))
        .unwrap_or_default();

    let body = EmbedResponse {
        note: resolved.path,
        title: resolved.title,
        html,
        found,
    };
    let body = match serde_json::to_string(&body) {
        Ok(body) => body,
        Err(error) => return server_error(&Error::Config(error.to_string())),
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json"),
            // Note content. Nothing between here and the browser should keep a copy, and a
            // cached embed would outlive the permission that allowed it.
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

/// Resolves one wikilink reference for one caller, or the response to send instead.
///
/// The shared half of **E7** and of wikilink navigation (§8.2): three filters, and the
/// order matters. `AuthorizedVault` establishes membership and that the *source* note is
/// readable (E1) — `from` steers §4.3's nearest-path tie-break, so a caller who could name
/// any folder as their vantage point could learn from the answer which notes live in one
/// they have no access to. The index [`Reader`](mb_index::Reader) then resolves against that
/// caller's readable set, so an unreadable target is not a candidate (E9). And the read goes
/// back through the repository, which re-checks the resolved path before touching the file:
/// the index says *which* note, never that it may be read.
///
/// The source is read even by callers that only want the name, because a resolution nobody
/// can read is not a resolution — and reading it is the only proof of that which does not
/// trust the index.
///
/// Every failure is the empty-handed [`workspace_denied`]: an unknown vault, a non-member, a
/// reference to nothing and a reference to something unreadable are one answer, because
/// §6.5 does not allow them to be distinguishable.
fn resolve_reference(
    state: &Arc<AppState>,
    slug: &str,
    target: &str,
    from: &str,
    headers: &HeaderMap,
) -> Result<(Arc<Vault>, mb_index::Target, String), Box<Response>> {
    let Some(vault) = state.vault(slug) else {
        return Err(Box::new(workspace_denied()));
    };
    let Some(access) = state.access_for(vault.slug()) else {
        return Err(Box::new(workspace_denied()));
    };
    let Some(user) = state.vault_user(vault.slug(), headers) else {
        return Err(Box::new(workspace_denied()));
    };
    let view = AuthorizedVault::new(&vault, &access, user.clone());
    let Ok(from) = view.identity(from) else {
        return Err(Box::new(workspace_denied()));
    };
    let Some(index) = state.indexes.get(&vault) else {
        return Err(Box::new(server_error(&Error::Config(
            "no index for this vault".to_string(),
        ))));
    };
    let Ok(mut index) = index.lock() else {
        return Err(Box::new(server_error(&Error::Config(
            "the index lock is poisoned".to_string(),
        ))));
    };
    let resolved = match index
        .reader(&access, &user)
        .and_then(|reader| reader.resolve(&from, target))
    {
        Ok(Some(resolved)) => resolved,
        Ok(None) => return Err(Box::new(workspace_denied())),
        Err(error) => {
            return Err(Box::new(server_error(&Error::Config(error.to_string()))));
        }
    };
    drop(index);
    let Ok(source) = view.read(&resolved.path) else {
        return Err(Box::new(workspace_denied()));
    };
    Ok((vault, resolved, source))
}

#[derive(Deserialize)]
struct ResolveQuery {
    /// The note the reference was written in — see [`resolve_reference`].
    from: String,
}

#[derive(serde::Serialize)]
struct ResolveResponse {
    /// The canonical identity, which is what a tab is keyed by and what a sync room is
    /// named by. Opening a tab on the *name* instead would give one note two tabs.
    note: String,
    title: Option<String>,
}

/// `GET /api/v1/vaults/{slug}/resolve/{target}` — which note a wikilink means (§4.3, §8.2).
///
/// Enforcement point **E7/E9**, through [`resolve_reference`]. Separate from the embed route
/// because following a link needs the *name* and not the content: the answer is two strings,
/// and a client that had to fetch a rendered note to find out where a link goes would fetch
/// one on every click.
///
/// Resolution cannot happen on the client. §4.3 resolves a name collision by nearest path
/// among the notes the asking user may read, so the answer differs per user — which is E9,
/// and is the reason there is a route here at all rather than a lookup in the note index the
/// quick switcher already holds.
async fn note_resolve(
    State(state): State<Arc<AppState>>,
    AxumPath((slug, target)): AxumPath<(String, String)>,
    Query(query): Query<ResolveQuery>,
    headers: HeaderMap,
) -> Response {
    let (_, resolved, _) = match resolve_reference(&state, &slug, &target, &query.from, &headers) {
        Ok(resolution) => resolution,
        Err(response) => return *response,
    };
    let body = ResolveResponse {
        note: resolved.path,
        title: resolved.title,
    };
    let body = match serde_json::to_string(&body) {
        Ok(body) => body,
        Err(error) => return server_error(&Error::Config(error.to_string())),
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json"),
            // A note title, filtered per user. Nothing should keep a copy.
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

/// The `anchor_kind`/`anchor` pair as the model's `Option<Anchor>`.
///
/// `Err` for a pair that cannot exist: `schema.json` requires `none` to carry no text and
/// every other kind to carry some, and a request that breaks that is a client bug or a
/// probe rather than a state to guess at.
fn anchor_from(kind: &str, anchor: &str) -> Result<Option<mb_core::model::Anchor>, ()> {
    match (kind, anchor) {
        ("" | "none", "") => Ok(None),
        ("heading", text) if !text.is_empty() => {
            Ok(Some(mb_core::model::Anchor::Heading(text.to_string())))
        }
        ("block", text) if !text.is_empty() => {
            Ok(Some(mb_core::model::Anchor::Block(text.to_string())))
        }
        _ => Err(()),
    }
}

/// The element Vite's `index.html` carries for this server to fill in.
///
/// An exact string rather than a parse: the file is generated by our own build, the marker is
/// commented in `web/index.html` as belonging to the server, and a missing one is an error
/// rather than something to recover from. Pulling in an HTML parser to find one known element
/// would be a dependency on the critical path for no gain (§21.2).
const BOOTSTRAP_MARKER: &str =
    "<div id=\"app\" data-vault=\"\" data-note=\"\" data-user=\"\" data-vault-theme=\"\"></div>";

fn workspace_page(
    state: &AppState,
    vault: &Vault,
    headers: &HeaderMap,
    note: &str,
) -> Option<Response> {
    let root = state.web_root.as_ref()?;
    let user = state.authenticated_user(headers)?;
    let index = std::fs::read_to_string(root.join("index.html")).ok()?;
    // why: the caller's own vault-wide role is not a secret from them, and the client needs
    // it only to decide whether to offer Settings. Every settings route re-checks it.
    let owner = state
        .access_for(vault.slug())
        .is_some_and(|access| AuthorizedVault::new(vault, &access, user.clone()).is_owner());
    let accent = vault.accent();
    let Some(page) = inject_bootstrap(
        &index,
        &Bootstrap {
            vault: vault.slug().as_str(),
            note,
            user: user.as_str(),
            media_max_dimension: vault.media_max_dimension(),
            theme: vault.theme(),
            accent: accent.as_ref(),
            owner,
            desktop: state.desktop.is_some(),
        },
    ) else {
        return Some(server_error(&Error::Config(format!(
            "{}/index.html does not contain the bootstrap element; the frontend build does not match this server",
            root.display()
        ))));
    };
    Some(([(header::CONTENT_SECURITY_POLICY, EDITOR_CSP)], Html(page)).into_response())
}

/// Fills the bootstrap element in, or `None` if this bundle has no such element.
///
/// The note's body is deliberately absent (`SPEC.md` §3.3): content reaches the browser over
/// the CRDT and nowhere else, so this page is never a second source of truth for it.
struct Bootstrap<'a> {
    vault: &'a str,
    note: &'a str,
    user: &'a str,
    media_max_dimension: u32,
    theme: &'a str,
    accent: Option<&'a crate::settings::Accent>,
    owner: bool,
    /// Served by the desktop app's embedded server (§7.6.8), where there is no one to log
    /// out: the guard signs the window straight back in.
    desktop: bool,
}

fn inject_bootstrap(index: &str, bootstrap: &Bootstrap<'_>) -> Option<String> {
    let Bootstrap {
        vault,
        note,
        user,
        media_max_dimension,
        theme,
        accent,
        owner,
        desktop,
    } = *bootstrap;
    if !index.contains(BOOTSTRAP_MARKER) {
        return None;
    }
    // why: a note path is a filename, and a filename may legally contain a double quote.
    // Interpolated raw, `data-note` closes its own attribute and the rest of the name becomes
    // markup — stored XSS authored by anyone who can write a file into the vault. Every
    // attribute goes through the same escape the server-rendered path uses.
    let mut element = String::from("<div id=\"app\" data-vault=\"");
    push_escaped_attr(&mut element, vault);
    element.push_str("\" data-note=\"");
    push_escaped_attr(&mut element, note);
    element.push_str("\" data-user=\"");
    push_escaped_attr(&mut element, user);
    element.push_str("\" data-media-max-dimension=\"");
    element.push_str(&media_max_dimension.to_string());
    element.push_str("\" data-vault-theme=\"");
    push_escaped_attr(&mut element, theme);
    if let Some(accent) = accent {
        element.push_str("\" data-vault-accent=\"");
        push_escaped_attr(&mut element, accent.as_str());
    }
    if owner {
        element.push_str("\" data-vault-owner=\"true");
    }
    if desktop {
        element.push_str("\" data-desktop=\"true");
    }
    if note.is_empty() {
        element.push_str("\" data-home=\"true");
    }
    element.push_str("\"></div>");
    Some(index.replace(BOOTSTRAP_MARKER, &element))
}

/// The policy for the one page that runs JavaScript.
///
/// The server-rendered pages get `default-src 'none'` and nothing else because they need
/// nothing else. This page needs a real policy, and it went out through M5 with none at all
/// — the one page with a script, a WebSocket and untrusted note content in it.
///
/// Each allowance is here because something breaks without it, and the E2E suite is what
/// says so: `'wasm-unsafe-eval'` for instantiating `mb-wasm` (§5.2), `'unsafe-inline'` under
/// `style-src` because ProseMirror and the presence decorations set `style` attributes on
/// elements, `blob:` for images the editor creates locally and for the workers §21.3 puts
/// long work on. `object-src 'self'` permits only the inline PDF viewer's authenticated
/// same-origin object; user-authored HTML never reaches the editor DOM. `connect-src 'self'`
/// covers the sync socket: a same-origin `ws://` is
/// `'self'` under CSP3. **`form-action 'none'`** is safe here and only here — this page has
/// no form; putting it on the sign-in page is what broke logging in during M5.
const EDITOR_CSP: &str = "default-src 'none'; \
     script-src 'self' 'wasm-unsafe-eval'; \
     manifest-src 'self'; \
     style-src 'self' 'unsafe-inline'; \
     img-src 'self' data: blob:; \
     object-src 'self'; \
     font-src 'self'; \
     connect-src 'self'; \
     worker-src 'self' blob:; \
     base-uri 'none'; \
     form-action 'none'; \
     frame-ancestors 'none'";

/// The unbootstrapped application shell, for a navigation the network cannot answer (§7.4).
///
/// The Vite `index.html` verbatim: the same bytes served for a note page, with the bootstrap
/// element still empty. The service worker precaches it and answers `/v/<vault>/<note>` with
/// it while offline, and the client works out which note it is from the URL.
///
/// **Served without authentication, deliberately.** It carries no vault data — it is the
/// public bundle's HTML, whose script and stylesheet are already public under `/assets/`.
/// Gating it would add a failure mode without closing anything: the service worker fetches
/// it during install, so an expired session would leave a browser with no offline shell and
/// no way to notice.
async fn app_shell(State(state): State<Arc<AppState>>) -> Response {
    let Some(body) = web_root_file(&state, "index.html") else {
        return not_found().await;
    };
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            // `no-cache` rather than a max-age: the shell is not content-addressed, and a
            // browser holding an old one holds a page that asks for chunks a later build
            // deleted. Revalidation is one conditional request per navigation, and the
            // service worker is what makes those rare.
            (header::CACHE_CONTROL, "no-cache"),
            (header::CONTENT_SECURITY_POLICY, EDITOR_CSP),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        Html(body),
    )
        .into_response()
}

/// The service worker (§7.4), which `web/scripts/build-sw.ts` emits into the build root.
///
/// `no-cache` matters more here than anywhere else: this file is how a browser learns that
/// a new build exists, so an HTTP cache answering for it pins that browser to one version's
/// precache list. The client asks for the same thing from its side with
/// `updateViaCache: "none"`; both, because either alone is one configuration away from a
/// user stuck on last month's bundle.
async fn service_worker(State(state): State<Arc<AppState>>) -> Response {
    let Some(body) = web_root_file(&state, "sw.js") else {
        return not_found().await;
    };
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
            // Scope is `/` by default for a worker served from the root; the header is what
            // keeps that true if the file ever moves.
            (HeaderName::from_static("service-worker-allowed"), "/"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response()
}

/// The installable-application manifest (§7.4).
///
/// Unauthenticated because a browser fetches a manifest anonymously — the request omits
/// credentials — so an authenticated route here would 404 on every page load. It contains
/// the application's name and icon and nothing about any vault.
async fn web_manifest(State(state): State<Arc<AppState>>) -> Response {
    let Some(body) = web_root_file(&state, "manifest.webmanifest") else {
        return not_found().await;
    };
    (
        [
            (header::CONTENT_TYPE, "application/manifest+json"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response()
}

/// The application icon, referenced by both the page and the manifest.
async fn app_icon(State(state): State<Arc<AppState>>) -> Response {
    let Some(body) = web_root_file(&state, "icon.svg") else {
        return not_found().await;
    };
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response()
}

/// Reads one named file from the build root, or `None` if there is no build root.
///
/// `name` is a literal at every call site, which is what makes this safe without a
/// containment check: there is no caller-supplied path component to escape with. Anything
/// user-named goes through `asset`, which canonicalizes and checks containment.
fn web_root_file(state: &AppState, name: &str) -> Option<String> {
    let root = state.web_root.as_ref()?;
    std::fs::read_to_string(root.join(name)).ok()
}

async fn asset(
    State(state): State<Arc<AppState>>,
    AxumPath(asset): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some(root) = &state.web_root else {
        return not_found().await;
    };
    // why: Vite emits `dist/index.html` plus `dist/assets/*`, and the HTML it generates asks
    // for `/assets/<file>`. Resolving that against the build root rather than its `assets`
    // directory made every real bundle 404 and the page load blank — while the test passed,
    // because it asked for `/assets/assets/app.js` and so encoded the bug it should have
    // caught.
    //
    // Containment is checked against that same `assets` directory, not the build root: they
    // are no longer the same directory, and a check against the wider one lets `..` walk back
    // out into whatever else the operator happens to keep beside their bundle.
    let Ok(base) = root.join("assets").canonicalize() else {
        return not_found().await;
    };
    let Ok(path) = base.join(&asset).canonicalize() else {
        return not_found().await;
    };
    if !path.starts_with(&base) || !path.is_file() {
        return not_found().await;
    }
    // why: compressed here rather than by the `compress` layer, which would otherwise gzip
    // the same immutable 945 KB WebAssembly module for every visitor. Measured: 31.5 ms at
    // level 9 against 0.6 ms to serve it from cache, and level 9 is only 783 bytes better
    // than the default level 6 — so a cache is what makes the smallest available body worth
    // asking for at all (§21.7). The layer then passes this response through untouched,
    // because it already carries a `Content-Encoding`.
    let content_type = content_type(&asset);
    let compressible = crate::compress::is_compressible_type(content_type);
    let gzip =
        if compressible && crate::compress::accepts_gzip(headers.get(header::ACCEPT_ENCODING)) {
            state.compressed_asset(&path)
        } else {
            None
        };
    let body = match gzip {
        Some(ref bytes) => bytes.clone(),
        None => match std::fs::read(&path) {
            Ok(bytes) => axum::body::Bytes::from(bytes),
            Err(_) => return not_found().await,
        },
    };

    let mut response = (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
            // Content types here are inferred from a file extension, so tell the browser not
            // to second-guess them: a sniffed type is a script-execution decision.
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response();
    if compressible {
        // On the uncompressed answer too: without it a cache that stored this is free to
        // hand it to a client that asked for gzip, and the gzipped one to a client that did
        // not. An incompressible type has one representation, so it says nothing there.
        response
            .headers_mut()
            .insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    }
    if gzip.is_some() {
        response
            .headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    response
}

fn content_type(path: &str) -> &'static str {
    if path.ends_with(".js") {
        "text/javascript; charset=utf-8"
    } else if path.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if path.ends_with(".wasm") {
        "application/wasm"
    } else if path.ends_with(".png") {
        "image/png"
    } else {
        "application/octet-stream"
    }
}

#[derive(Debug, Deserialize)]
struct LoginForm {
    username: String,
    password: String,
    /// Where to go after signing in. Only a device approval (§6.8.1) is honoured.
    #[serde(default)]
    next: String,
}

async fn login(State(state): State<Arc<AppState>>, Form(form): Form<LoginForm>) -> Response {
    // E38: with password sign-in switched off, a posted password is refused before it is
    // checked, so the form being hidden is not the only thing keeping it off.
    if !state.sign_in_options().passwords {
        return (
            StatusCode::FORBIDDEN,
            page_with(
                PagePolicy::SignIn,
                "Sign in",
                &login_form_returning(
                    &state.sign_in_options(),
                    Some("Sign in with your identity provider."),
                    "",
                    "",
                ),
            ),
        )
            .into_response();
    }
    let Ok(auth) = state.security.auth.lock() else {
        return server_error(&Error::Auth("authentication lock poisoned".to_string()));
    };
    let Ok(Some(user)) = auth.authenticate(&form.username, &form.password) else {
        if let Err(error) = state.audit_login(&form.username, AuditResult::Denied) {
            return server_error(&error);
        }
        return (
            StatusCode::UNAUTHORIZED,
            page_with(
                PagePolicy::SignIn,
                "Sign in",
                &login_form_returning(
                    &state.sign_in_options(),
                    Some("Invalid username or password."),
                    &form.username,
                    &form.next,
                ),
            ),
        )
            .into_response();
    };
    let Ok(token) = auth.create_session(user.id, unix_seconds().saturating_add(30 * 24 * 60 * 60))
    else {
        return server_error(&Error::Auth("creating session failed".to_string()));
    };
    if let Err(error) = state.audit_login(&user.username, AuditResult::Success) {
        drop(auth.revoke_session(&token));
        return server_error(&error);
    }
    let Ok(signed) = auth.signed_session_cookie(&token) else {
        drop(auth.revoke_session(&token));
        return server_error(&Error::Auth("signing session cookie failed".to_string()));
    };
    let cookie = format!(
        "mb_session={signed}; HttpOnly; SameSite=Lax; Path=/; Max-Age={}",
        30 * 24 * 60 * 60
    );
    let location = if devices::valid_login_next(&form.next) {
        form.next.as_str()
    } else {
        "/"
    };
    (
        StatusCode::SEE_OTHER,
        [
            (header::LOCATION, location),
            (header::SET_COOKIE, cookie.as_str()),
        ],
    )
        .into_response()
}

/// Ends the browser session and returns to the sign-in page.
///
/// Logout is deliberately idempotent: an expired or already-revoked cookie still gets
/// cleared, so a stale browser can always recover without editing its cookies manually.
async fn logout(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    // One let-chain rather than five nested `if let`s: every condition here is sequential
    // and short-circuiting, and clippy refuses the nested form (`collapsible_if`). A session
    // that cannot be identified is simply not revoked — the cookie is cleared below either
    // way, so a caller loses the session whether or not the server could name it.
    if let Some(cookie) = session_cookie(&headers)
        && let Ok(auth) = state.security.auth.lock()
        && let Ok(Some(_)) = auth.authenticate_signed_session_cookie(cookie)
        && let Some((raw_token, _)) = cookie.split_once('.')
        && let Some(token) = mb_auth::SessionToken::from_secret(raw_token)
    {
        drop(auth.revoke_session(&token));
    }
    (
        StatusCode::SEE_OTHER,
        [
            (header::LOCATION, "/"),
            (
                header::SET_COOKIE,
                "mb_session=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0",
            ),
        ],
    )
        .into_response()
}

impl AppState {
    fn allow_share_ip(&self, peer: Option<IpAddr>) -> bool {
        peer.is_none_or(|peer| {
            let now = std::time::Instant::now();
            self.share_ip_budgets
                .lock()
                .map(|mut budgets| allow_ip_request(&mut budgets, peer, now))
                .unwrap_or(false)
        })
    }

    fn allow_share_token(&self, token: &mb_auth::ShareToken) -> bool {
        let Ok(mut budgets) = self.share_budgets.lock() else {
            return false;
        };
        let now = std::time::Instant::now();
        budgets.retain(|_, budget| {
            now.duration_since(budget.window) < std::time::Duration::from_secs(60)
        });
        let budget = budgets
            .entry(token.media_scope())
            .or_insert_with(ClipBudget::new);
        if budget.used >= MAX_SHARE_REQUESTS_PER_TOKEN_PER_MINUTE {
            return false;
        }
        budget.used += 1;
        true
    }

    fn audit_share(
        &self,
        actor: Option<&str>,
        vault: Option<&str>,
        target: &str,
        result: AuditResult,
        peer: Option<IpAddr>,
    ) -> Result<(), Error> {
        let Some(audit) = &self.security.audit else {
            return Ok(());
        };
        let timestamp = crate::audit::unix_seconds().to_string();
        let source_ip = peer.map(|address| address.to_string());
        let targets = [target.to_string()];
        audit
            .append(&AuditEvent {
                timestamp: &timestamp,
                actor,
                source_ip: source_ip.as_deref(),
                vault,
                action: AuditAction::ShareLink,
                targets: &targets,
                result,
            })
            .map_err(|error| Error::Auth(format!("writing audit log: {error}")))
    }

    fn audit_note(
        &self,
        action: AuditAction,
        actor: &Username,
        vault: &Vault,
        target: &str,
    ) -> Result<(), Error> {
        let Some(audit) = &self.security.audit else {
            return Ok(());
        };
        let targets = [target.to_string()];
        audit
            .append(&AuditEvent {
                timestamp: &crate::audit::unix_seconds().to_string(),
                actor: Some(actor.as_str()),
                source_ip: None,
                vault: Some(vault.slug().as_str()),
                action,
                targets: &targets,
                result: AuditResult::Success,
            })
            .map_err(|error| Error::Auth(format!("writing audit log: {error}")))
    }

    fn audit_login(&self, actor: &str, result: AuditResult) -> Result<(), Error> {
        let Some(audit) = &self.security.audit else {
            return Ok(());
        };
        let targets: [String; 0] = [];
        audit
            .append(&AuditEvent {
                timestamp: &crate::audit::unix_seconds().to_string(),
                actor: Some(actor),
                source_ip: None,
                vault: None,
                action: AuditAction::Login,
                targets: &targets,
                result,
            })
            .map_err(|error| Error::Auth(format!("writing audit log: {error}")))
    }

    /// The process's document rooms, for an operation that has to close one (§6.6).
    fn sync_registry(&self) -> &SyncRegistry {
        &self.security.sync
    }

    /// The audit writer, when this deployment has one.
    fn audit_log(&self) -> Option<&AuditLog> {
        self.security.audit.as_ref()
    }

    fn authenticated_user(&self, headers: &HeaderMap) -> Option<Username> {
        let token = session_cookie(headers)?;
        let auth = self.security.auth.lock().ok()?;
        let user = auth.authenticate_signed_session_cookie(token).ok()??;
        Username::parse(&user.username).ok()
    }

    fn is_server_admin(&self, headers: &HeaderMap) -> bool {
        let Some(username) = self.authenticated_user(headers) else {
            return false;
        };
        self.security
            .auth
            .lock()
            .ok()
            .and_then(|auth| auth.user_by_username(username.as_str()).ok().flatten())
            .is_some_and(|user| user.is_admin && !user.disabled)
    }

    /// The vault's current policy. Cloned out of the lock so no caller pins a stale one.
    fn access_for(&self, slug: &Slug) -> Option<Arc<mb_core::Access>> {
        let access = self.security.access.read().ok()?;
        let policy = access.get(slug).map(|vault| Arc::clone(&vault.policy))?;
        // why: here, the one place every permission check reads a policy from, so a group
        // grant applies at every enforcement point without any of them knowing (M20b). A
        // policy that names no group is returned as it is.
        if !policy.has_group_grants() {
            return Some(policy);
        }
        let groups = self.user_groups.read().ok()?;
        Some(Arc::new(policy.with_user_groups(&groups)))
    }

    /// Reloads every account's provider groups from the auth database.
    pub(super) fn reload_groups(&self) {
        let stored = self
            .security
            .auth
            .lock()
            .ok()
            .and_then(|auth| auth.all_groups().ok())
            .unwrap_or_default();
        if let Ok(mut groups) = self.user_groups.write() {
            *groups = parse_groups(stored);
        }
    }

    fn authorized_vault<'a>(
        &self,
        vault: &'a Vault,
        access: &'a mb_core::Access,
        headers: &HeaderMap,
    ) -> Option<AuthorizedVault<'a>> {
        let user = self.vault_user(vault.slug(), headers)?;
        Some(AuthorizedVault::new(vault, access, user))
    }

    /// The authenticated caller, by session cookie, this vault's API token or a device token.
    ///
    /// Separate from [`AppState::authorized_vault`] for callers that need the name as well
    /// as the view — the index reader is constructed from a user, not from a vault.
    fn vault_user(&self, slug: &Slug, headers: &HeaderMap) -> Option<Username> {
        self.authenticated_user(headers)
            .or_else(|| self.api_token_user(slug, headers))
            .or_else(|| self.device_user(headers))
    }

    fn clip_actor(&self, slug: &Slug, headers: &HeaderMap) -> Option<ClipActor> {
        if bearer_token(headers).is_none()
            && let Some(user) = self.authenticated_user(headers)
        {
            return Some(ClipActor {
                user,
                token_role: None,
            });
        }
        let token = mb_auth::ApiToken::from_secret(bearer_token(headers)?)?;
        let auth = self.security.auth.lock().ok()?;
        let scope = auth.authenticate_api_token(&token).ok()??;
        if scope.vault_slug != slug.as_str()
            || !matches!(scope.role, mb_core::Role::Owner | mb_core::Role::Editor)
        {
            return None;
        }
        let user = auth.user_by_id(scope.user_id).ok()??;
        Some(ClipActor {
            user: Username::parse(&user.username).ok()?,
            token_role: Some(scope.role),
        })
    }

    /// Re-reads any `access.toml` that changed on disk, failing closed on a bad one.
    ///
    /// why: `AGENTS.md` §3.1 requires per-frame authorization, which is only meaningful if
    /// the policy can actually change under an open connection. Without this, a revocation
    /// written to disk — including one `invites.rs` writes itself — took effect at the next
    /// restart, so E3 and E4's re-checks consulted a map that could never move.
    ///
    /// A malformed file installs a deny-all policy rather than keeping the last good one:
    /// §3.1 says malformed input denies everything, and silently serving a superseded ACL
    /// is exactly the "permission check you forgot" this project treats as a breach.
    pub fn reload_access(&self) -> Vec<String> {
        let vaults = self.vault_snapshot();
        let Ok(mut access) = self.security.access.write() else {
            return vec!["access policy lock poisoned".to_string()];
        };
        let mut errors = Vec::new();
        for vault in &vaults {
            let slug = vault.slug();
            let path = vault.root().join("access.toml");
            let stamp = FileStamp::of(&path);
            let Some(current) = access.get(slug) else {
                continue;
            };
            if current.source == stamp {
                continue;
            }
            let policy = match AccessFile::load(vault.root()) {
                Ok(file) => Arc::new(file.policy().clone()),
                Err(error) => {
                    errors.push(format!("{slug}: {error}; denying all access to this vault"));
                    Arc::new(mb_core::Access::default())
                }
            };
            access.insert(
                slug.clone(),
                VaultAccess {
                    policy,
                    source: stamp,
                },
            );
        }
        errors
    }

    /// Revokes an API token. Test-only seam for driving revocation against a live server.
    #[doc(hidden)]
    /// Writes every open note's pending Markdown now. For tests that read files after
    /// sync traffic, without waiting out the write debounce.
    pub fn sync_flush_for_test(&self) {
        drop(self.security.sync.flush_all());
    }

    /// Revokes every device token. For tests of what a revoked desktop replica does.
    pub fn revoke_all_devices_for_test(&self) {
        if let Ok(auth) = self.security.auth.lock() {
            for id in 1..=1_000 {
                drop(auth.revoke_device_by_id(mb_auth::DeviceId::new(id)));
            }
        }
    }

    pub fn revoke_api_token_for_test(&self, token: &mb_auth::ApiToken) {
        if let Ok(auth) = self.security.auth.lock() {
            drop(auth.revoke_api_token(token));
        }
    }

    /// Resolves the identity a sync frame acts as, for the vault that frame names.
    ///
    /// An API token is re-authenticated here on every frame, and must be scoped to exactly
    /// the vault being addressed. A revoked, unknown or wrong-vault token resolves to no
    /// user at all, which the caller turns into the same neutral denial an unreadable note
    /// gets — it never reveals that the vault or note exists.
    ///
    /// A token grants no access by itself: the resolved username is then run through the
    /// vault's ACL like any other, so a token cannot outrank the person who issued it.
    fn websocket_user(&self, auth: &WebsocketAuth, vault_slug: &str) -> Option<Username> {
        match auth {
            WebsocketAuth::Session(user) => Some(user.clone()),
            WebsocketAuth::ApiToken(token) => {
                let auth = self.security.auth.lock().ok()?;
                let scope = auth.authenticate_api_token(token).ok()??;
                if scope.vault_slug != vault_slug {
                    return None;
                }
                let user = auth.user_by_id(scope.user_id).ok()??;
                Username::parse(&user.username).ok()
            }
            // why: re-authenticated per frame like an API token (E3), so revoking the device
            // or disabling its user denies the next frame on an already-open socket.
            WebsocketAuth::Device(token) => {
                let auth = self.security.auth.lock().ok()?;
                let identity = auth.authenticate_device_token(token).ok()??;
                Username::parse(&identity.user.username).ok()
            }
        }
    }

    /// Resolves and authorizes one sync frame's target, or denies it neutrally.
    ///
    /// Returns only readable targets, so a caller can never act on a role of
    /// [`mb_core::Role::None`]. Every failure yields the same [`SYNC_DENIED`] frame.
    fn sync_target(
        &self,
        user: &Username,
        slug: &str,
        note: &str,
    ) -> Result<(Arc<Vault>, crate::vault::CanonicalNote, mb_core::Role), ServerFrame> {
        self.vault(slug)
            .and_then(|vault| {
                // Resolve first: clients must not create arbitrary documents by naming them,
                // and the resolved identity — not `note` — is what keys the document's room.
                let canonical = vault.canonical_note(note).ok()?;
                let path = mb_core::NotePath::parse(note).ok()?;
                let access = self.access_for(vault.slug())?;
                let role = access.effective_role(user, &path);
                (role != mb_core::Role::None).then_some((vault, canonical, role))
            })
            .ok_or(SYNC_DENIED)
    }

    fn api_token_user(&self, vault: &Slug, headers: &HeaderMap) -> Option<Username> {
        let token = bearer_token(headers)?;
        let token = mb_auth::ApiToken::from_secret(token)?;
        let auth = self.security.auth.lock().ok()?;
        let scope = auth.authenticate_api_token(&token).ok()??;
        if scope.vault_slug != vault.as_str() {
            return None;
        }
        let user = auth.user_by_id(scope.user_id).ok()??;
        // The repository applies the issuer's current ACL, so this token cannot retain or
        // escalate access after a permission change. Its non-none scoped role is an upper
        // bound for future write routes; these read-only routes need no extra widening.
        Username::parse(&user.username).ok()
    }
}

fn allow_ip_request(
    budgets: &mut HashMap<IpAddr, ClipBudget>,
    peer: IpAddr,
    now: std::time::Instant,
) -> bool {
    budgets
        .retain(|_, budget| now.duration_since(budget.window) < std::time::Duration::from_secs(60));
    let budget = budgets.entry(peer).or_insert_with(ClipBudget::new);
    if budget.used >= MAX_SHARE_REQUESTS_PER_IP_PER_MINUTE {
        return false;
    }
    budget.used += 1;
    true
}

fn session_cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|part| part.trim().strip_prefix("mb_session="))
}

fn share_cookie<'a>(headers: &'a HeaderMap, media_scope: &str) -> Option<&'a str> {
    if media_scope.len() != 64
        || !media_scope
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    let expected_name = format!("mb_share_{media_scope}");
    headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|cookies| {
            cookies.split(';').find_map(|cookie| {
                let (name, value) = cookie.trim().split_once('=')?;
                (name == expected_name).then_some(value)
            })
        })
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

fn unix_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_secs()).ok())
        .unwrap_or(0)
}

fn login_page(options: &oidc::SignInOptions<'_>) -> Html<String> {
    page_with(
        PagePolicy::SignIn,
        "Sign in",
        &login_form_returning(options, None, "", ""),
    )
}

/// The sign-in form, optionally above the reason a previous attempt failed.
///
/// why: the failed attempt renders the *form* again rather than a dead-end message. An
/// earlier revision returned only "Invalid username or password.", which left the browser on
/// a page with nothing to submit — the user's only route back was editing the address bar.
/// Carrying `username` forward means a mistyped password does not also cost the username.
/// Both the initial page and this one are `PagePolicy::SignIn`, because a page that carries
/// a form and forbids submitting it is the M5 outage all over again.
/// Returns to `next` after signing in when it is a device approval. Offers the configured
/// provider's button (§6.8.2) and, unless switched off, the password form.
fn login_form_returning(
    options: &oidc::SignInOptions<'_>,
    error: Option<&str>,
    username: &str,
    next: &str,
) -> String {
    let mut out = String::with_capacity(768);
    if let Some(provider) = options.provider {
        out.push_str("<div class=\"mb-form mb-provider\">");
        if !options.passwords
            && let Some(message) = error
        {
            out.push_str("<p class=\"mb-form-error\" role=\"alert\">");
            push_escaped_text(&mut out, message);
            out.push_str("</p>");
        }
        out.push_str("<a class=\"mb-button\" href=\"/oidc/start");
        if devices::valid_login_next(next) {
            out.push_str("?next=");
            push_escaped_attr(&mut out, &encode_query_value(next));
        }
        out.push_str("\">Sign in with ");
        push_escaped_text(&mut out, provider);
        out.push_str("</a></div>");
        if !options.passwords {
            return out;
        }
        out.push_str("<p class=\"mb-empty mb-or\">or with a password</p>");
    }
    out.push_str("<form class=\"mb-form\" method=\"post\" action=\"/login\">");
    if devices::valid_login_next(next) {
        out.push_str("<input type=\"hidden\" name=\"next\" value=\"");
        push_escaped_attr(&mut out, next);
        out.push_str("\" />");
    }
    if let Some(message) = error {
        // role="alert" so a screen reader hears the refusal rather than only sighted users
        // seeing it (AGENTS.md §4.4: no mouse-only, and no eyes-only, feature ships).
        out.push_str("<p class=\"mb-form-error\" role=\"alert\">");
        push_escaped_text(&mut out, message);
        out.push_str("</p>");
    }
    out.push_str(
        "<div class=\"mb-field\"><label for=\"mb-username\">Username</label>\
         <input id=\"mb-username\" name=\"username\" autocomplete=\"username\" required ",
    );
    // Focus goes where the work is: the empty form starts at the username, a refused one at
    // the password, which is the field that was almost certainly wrong.
    if error.is_none() {
        out.push_str("autofocus ");
    }
    out.push_str("value=\"");
    push_escaped_attr(&mut out, username);
    out.push_str("\" /></div>");
    out.push_str(
        "<div class=\"mb-field\"><label for=\"mb-password\">Password</label>\
         <input id=\"mb-password\" type=\"password\" name=\"password\" \
         autocomplete=\"current-password\" required ",
    );
    if error.is_some() {
        out.push_str("autofocus ");
    }
    out.push_str("/></div>");
    // The provider's button leads when there is one; the password form follows it quietly.
    out.push_str(if options.provider.is_some() {
        "<button class=\"mb-button mb-quiet\" type=\"submit\">Sign in with password</button></form>"
    } else {
        "<button class=\"mb-button\" type=\"submit\">Sign in</button></form>"
    });
    out
}

async fn not_found() -> Response {
    not_found_page()
}

/// The same refusal, callable from a handler that is not itself the fallback.
fn not_found_page() -> Response {
    (
        StatusCode::NOT_FOUND,
        page("Not found", "<p class=\"mb-empty\">No such note.</p>"),
    )
        .into_response()
}

fn server_error(e: &Error) -> Response {
    // why: the message goes to the log, not the page. An I/O error names a filesystem path,
    // and paths leak the shape of someone's private vault to whoever can reach the port.
    eprintln!("memberberry: {e}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        page("Error", "<p class=\"mb-empty\">Something went wrong.</p>"),
    )
        .into_response()
}

/// What a page is allowed to do, beyond the shared deny-everything baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PagePolicy {
    /// Renders untrusted note content. Submits nothing, loads nothing, executes nothing.
    Content,
    /// The sign-in page. Identical, except it may post its own form back to this origin.
    SignIn,
    /// The vault index. Carries the create-a-note form, so it posts to this origin too.
    VaultIndex,
    /// A public shared note. Loads only same-origin media and submits no forms.
    PublicContent,
    /// The public link password form, which posts back to its current URL.
    PublicPassword,
    /// The device approval form (§6.8.1). It posts to this origin, and that post redirects
    /// to the device's loopback callback, which `form-action` also governs.
    DeviceApproval,
    /// The vault picker. In the desktop app it carries a server's Sign in again form and
    /// the Disconnect dialogs (§7.6.11), which post to this origin. It shows vault names and
    /// counts, never note content.
    Picker,
    /// The trusted MCP management page uses a same-origin script and JSON API.
    McpSettings,
}

impl PagePolicy {
    /// The `form-action` source list this policy permits.
    fn form_action(self) -> &'static str {
        match self {
            // why: `'none'` on every page made the sign-in form unsubmittable, so nobody
            // could log in with a browser at all. Only this page has a form, and it posts
            // to its own origin; the note pages keep the stricter rule they need.
            Self::SignIn | Self::VaultIndex | Self::Picker | Self::PublicPassword => "'self'",
            // why: a browser applies `form-action` to the redirect after a submit, so with
            // `'self'` alone the approval would be blocked on its way back to the device.
            // Loopback on any port is exactly the set `valid_redirect_uri` accepts.
            Self::DeviceApproval => "'self' http://127.0.0.1:*",
            Self::Content | Self::PublicContent | Self::McpSettings => "'none'",
        }
    }

    fn is_public(self) -> bool {
        matches!(self, Self::PublicContent | Self::PublicPassword)
    }
}

/// Wraps a fragment in a minimal document.
///
/// Deliberately one self-contained file with no external assets: M0 has no build step, and
/// a page that renders with no network round trips is also the one that still works when
/// the JavaScript of later milestones fails.
fn page(title: &str, body: &str) -> Html<String> {
    page_with(PagePolicy::Content, title, body)
}

fn page_with(policy: PagePolicy, title: &str, body: &str) -> Html<String> {
    let mut out = String::with_capacity(body.len() + TOKENS.len() + STYLE.len() + 512);
    out.push_str("<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\" />\n");
    out.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\" />\n");
    if !policy.is_public() {
        // why: authenticated reverse proxies need cookies even for same-origin manifests.
        out.push_str("<link rel=\"manifest\" href=\"/manifest.webmanifest\" crossorigin=\"use-credentials\" />\n");
    }
    if policy.is_public() {
        out.push_str("<meta name=\"robots\" content=\"noindex, nofollow, noarchive\" />\n");
    }
    // why: the notes being rendered are untrusted content. A restrictive CSP is a second
    // line of defence behind the escaping in `mb_core::html` — if an escaping bug ever
    // lands, this stops it becoming script execution.
    out.push_str(
        "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
         img-src 'self' data:; manifest-src 'self'; style-src 'unsafe-inline'; base-uri 'none'; form-action ",
    );
    out.push_str(policy.form_action());
    if policy == PagePolicy::McpSettings {
        out.push_str("; script-src 'self'; connect-src 'self'");
    }
    out.push_str("\" />\n");
    out.push_str("<link rel=\"icon\" href=\"data:image/svg+xml,");
    out.push_str(&encode_path(include_str!("../../../web/public/icon.svg")));
    out.push_str("\" type=\"image/svg+xml\" />\n");
    out.push_str("<title>");
    push_escaped_text(&mut out, title);
    out.push_str(" · Memberberry</title>\n<style>");
    out.push_str(TOKENS);
    out.push_str(STYLE);
    // why: the asset-free fallback/public host must render the same fixed note marks.
    out.push_str(NOTE_FORMAT);
    out.push_str("</style>\n</head>\n<body");
    // why: a class per page kind rather than a stylesheet per page. Sign-in and onboarding
    // are one decision each and are centred; the library is a listing and is not. Both are
    // the same document shell, so the difference is one attribute.
    match policy {
        PagePolicy::VaultIndex => out.push_str(" class=\"mb-library\""),
        PagePolicy::SignIn | PagePolicy::DeviceApproval => {
            out.push_str(" class=\"mb-auth\"");
        }
        PagePolicy::Content
        | PagePolicy::Picker
        | PagePolicy::McpSettings
        | PagePolicy::PublicContent
        | PagePolicy::PublicPassword => {}
    }
    out.push_str(">\n<header>");
    out.push_str(BRAND);
    if policy == PagePolicy::VaultIndex {
        out.push_str("<details class=\"mb-menu\"><summary>Menu</summary><nav aria-label=\"Account navigation\"><a href=\"/\">Your vaults</a><a href=\"/logout\">Log out</a></nav></details>");
    }
    out.push_str("</header>\n<main>\n");
    if policy == PagePolicy::VaultIndex {
        out.push_str("<a class=\"mb-library-back\" href=\"/\">← Your vaults</a><p class=\"mb-library-caption\">Your notebook</p>");
    }
    out.push_str("<h1 class=\"mb-page-title\">");
    push_escaped_text(&mut out, title);
    out.push_str("</h1>\n");
    out.push_str(body);
    out.push_str("\n</main>\n</body>\n</html>\n");
    Html(out)
}

fn push_escaped_text(out: &mut String, text: &str) {
    mb_core::html::escape_text(text, out);
}

fn push_escaped_attr(out: &mut String, text: &str) {
    mb_core::html::escape_attr(text, out);
}

/// Percent-encodes a whole query value, `/`, `?`, `&` and `=` included.
fn encode_query_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Percent-encodes a note path for a URL, keeping `/` as a separator.
fn encode_path(rel: &str) -> String {
    let mut out = String::with_capacity(rel.len());
    for byte in rel.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// How often due Markdown writes and pending filesystem events are applied.
const MAINTENANCE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// How often every open note is re-read regardless of what the watcher reported.
///
/// why: `SPEC.md` §3.4 names `notify` as the trigger, but a watcher is not a guarantee —
/// kernel queues overflow, network filesystems report nothing, and a large `git checkout`
/// is exactly the case that drops events. This sweep is the floor on how stale an open note
/// can get, and is the reason a lost event is a delay rather than a permanently wrong note.
const RECOVERY_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// How often the index reconciles the *whole* vault when the watcher has said nothing.
///
/// why: not the sync sweep's five seconds. A full reconcile lists and stamps every note, so
/// at the design target of 10 000 notes (A8) it is 10 000 syscalls; at five seconds that is
/// a directory walk every five seconds to discover nothing changed. The watcher covers every
/// change it can see within a tick, and this covers what it cannot — a dropped event, an
/// unwatchable root, a note deleted while the process was down.
const INDEX_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// What one maintenance tick hands to sync maintenance and to the index.
#[derive(Debug, PartialEq, Eq)]
struct TickChanges {
    sync: Changes,
    index: Changes,
}

/// Splits one tick's watcher report between sync maintenance and the index.
///
/// The recovery sweep widens only the sync pass to every open note; the index reconciles the
/// whole vault only on its own sweep or when the watcher itself lost track (`All`).
fn tick_changes(watched: Changes, recovery_due: bool, index_sweep_due: bool) -> TickChanges {
    // why: the index takes the watcher's own report, never the sync sweep's `All`. See
    // `INDEX_SWEEP_INTERVAL` for why a whole-vault reconcile does not belong at that cadence.
    let index = if index_sweep_due {
        Changes::All
    } else {
        watched.clone()
    };
    let sync = if recovery_due { Changes::All } else { watched };
    TickChanges { sync, index }
}

/// How often S3-backed vaults are made self-contained on local disk (§12.3).
const MEDIA_MATERIALIZE_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(24 * 60 * 60);

/// Time for the note write and index tick to replace an uploader-only preview grant (E11).
const MEDIA_UPLOAD_GRANT: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// How often abandoned media is reconciled after temporary upload grants expire.
const MEDIA_PRUNE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Serves until the process is asked to stop.
///
/// # Errors
///
/// Fails if the address cannot be bound or the server stops unexpectedly.
pub async fn serve(state: Arc<AppState>, addr: std::net::SocketAddr) -> Result<(), Error> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|source| Error::Bind { addr, source })?;
    serve_until(state, listener, shutdown()).await
}

/// Serves on an already-bound listener until `stop` resolves, then flushes and returns.
///
/// For the desktop app, which binds first so it knows its port before building the state,
/// and stops when its window closes rather than on a signal.
///
/// # Errors
///
/// Fails if the listener is unusable or the server stops unexpectedly.
pub async fn serve_until(
    state: Arc<AppState>,
    listener: tokio::net::TcpListener,
    stop: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<(), Error> {
    serve_listener(state, listener, stop).await
}

// why: the same running lifecycle is exercised with an ephemeral listener and a scoped
// shutdown future in tests, rather than mocking watching or launching a stable service.
async fn serve_listener(
    state: Arc<AppState>,
    listener: tokio::net::TcpListener,
    stop: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<(), Error> {
    let bound = listener.local_addr().map_err(Error::Serve)?;
    let mcp_listener = if let Some(config) = &state.mcp {
        let addr = config.addr;
        Some(
            tokio::net::TcpListener::bind(addr)
                .await
                .map_err(|source| Error::Bind { addr, source })?,
        )
    } else {
        None
    };
    println!("memberberry: listening on http://{bound}");
    let signal = Arc::new(WatchSignal::default());
    let watch_state = state.clone();
    let watch_signal = signal.clone();
    let (watcher, problems) =
        tokio::task::spawn_blocking(move || watch_state.start_watching(watch_signal))
            .await
            .map_err(|_| Error::Config("watcher startup failed".into()))??;
    for problem in problems {
        eprintln!("memberberry watcher: {problem}; falling back to the recovery sweep");
    }
    // why: the index is built before the first request rather than on the first tick. An
    // index that is still filling makes an empty backlinks panel mean two different things,
    // and "no backlinks yet" is indistinguishable from "no backlinks" to a reader and to a
    // test. Paying for it at startup is a cost an operator can see; the alternative is a
    // window nobody can see.
    let built = std::time::Instant::now();
    let index_state = Arc::clone(&state);
    let errors = tokio::task::spawn_blocking(move || index_state.maintain_index(&Changes::All))
        .await
        .unwrap_or_default();
    for error in &errors {
        eprintln!("memberberry index: {error}");
    }
    println!(
        "memberberry: index ready in {} ms",
        built.elapsed().as_millis()
    );

    #[cfg(all(test, target_os = "linux"))]
    {
        let serving = state.clone();
        tokio::task::spawn_blocking(move || serving.registration.serving())
            .await
            .map_err(|_| Error::Config("controlled serving readiness failed".into()))?;
    }
    let maintenance_state = Arc::clone(&state);
    let (stop_maintenance, mut maintenance_stop) = tokio::sync::oneshot::channel::<()>();
    let maintenance = tokio::spawn(async move {
        let mut interval = tokio::time::interval(MAINTENANCE_INTERVAL);
        let mut since_sweep = std::time::Duration::ZERO;
        let mut since_index_sweep = std::time::Duration::ZERO;
        let mut since_media_materialize = std::time::Duration::ZERO;
        let mut since_media_prune = std::time::Duration::ZERO;
        loop {
            tokio::select! {
                _ = &mut maintenance_stop => break,
                _ = interval.tick() => {}
            }
            since_sweep += MAINTENANCE_INTERVAL;
            since_index_sweep += MAINTENANCE_INTERVAL;
            since_media_materialize += MAINTENANCE_INTERVAL;
            since_media_prune += MAINTENANCE_INTERVAL;
            #[cfg(all(test, target_os = "linux"))]
            if !maintenance_state.registration.sweeps_enabled() {
                since_sweep = std::time::Duration::ZERO;
                since_index_sweep = std::time::Duration::ZERO;
            }
            let recovery_due = since_sweep >= RECOVERY_SWEEP_INTERVAL;
            if recovery_due {
                since_sweep = std::time::Duration::ZERO;
            }
            let index_sweep_due = since_index_sweep >= INDEX_SWEEP_INTERVAL;
            if index_sweep_due {
                since_index_sweep = std::time::Duration::ZERO;
            }
            let TickChanges {
                sync: changed,
                index: indexed,
            } = tick_changes(signal.take(), recovery_due, index_sweep_due);
            #[cfg(all(test, target_os = "linux"))]
            let observed = indexed.clone();
            let tick = Arc::clone(&maintenance_state);
            let errors = tokio::task::spawn_blocking(move || {
                #[cfg(all(test, target_os = "linux"))]
                tick.registration.maintenance();
                let (mut errors, flushed) = tick.maintain_sync_with_flushed(&changed);
                let index_changes = match indexed {
                    Changes::All => Changes::All,
                    Changes::Only(mut paths) => {
                        paths.extend(flushed);
                        Changes::Only(paths)
                    }
                };
                if !index_changes.is_empty() {
                    errors.extend(tick.maintain_index(&index_changes));
                }
                errors
            })
            .await;
            #[cfg(all(test, target_os = "linux"))]
            maintenance_state
                .registration
                .maintenance_completed(&observed);
            for error in errors.unwrap_or_default() {
                eprintln!("memberberry maintenance: {error}");
            }
            if since_media_materialize >= MEDIA_MATERIALIZE_INTERVAL {
                since_media_materialize = std::time::Duration::ZERO;
                for error in maintenance_state.materialize_media().await {
                    eprintln!("memberberry media maintenance: {error}");
                }
            }
            if since_media_prune >= MEDIA_PRUNE_INTERVAL {
                since_media_prune = std::time::Duration::ZERO;
                for error in maintenance_state.prune_media().await {
                    eprintln!("memberberry media cleanup: {error}");
                }
            }
        }
    });
    let stop = futures_util::FutureExt::shared(stop);
    let web = axum::serve(
        listener,
        router(Arc::clone(&state)).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(stop.clone());
    let served = if let Some(listener) = mcp_listener {
        let mcp =
            axum::serve(listener, mcp::router(Arc::clone(&state))).with_graceful_shutdown(stop);
        tokio::try_join!(web, mcp).map(|_| ())
    } else {
        web.await
    };
    // why: finish the in-flight blocking maintenance job before final flush/teardown.
    // Aborting its async waiter would detach that job and permit a concurrent note writer.
    let _ = stop_maintenance.send(());
    let _ = maintenance.await;
    #[cfg(all(test, target_os = "linux"))]
    {
        let stopped = state.clone();
        tokio::task::spawn_blocking(move || stopped.registration.stopped())
            .await
            .map_err(|_| Error::Config("controlled stopped observation failed".into()))?;
    }
    drop(watcher);
    for error in state.security.sync.flush_all() {
        eprintln!("memberberry sync shutdown flush: {error}");
    }
    served.map_err(Error::Serve)
}

/// Waits for the operator to ask the server to stop (`SPEC.md` §6.11).
///
/// Both signals, because the flush that follows is the durability contract and not a
/// courtesy: `SIGTERM` is what `systemctl stop`, `docker stop` and every process supervisor
/// send, and leaving it on the default disposition would kill the process outright — skipping
/// the flush, and stranding accepted edits in a sidecar until the next start recovered them.
/// `SIGINT` is the one a person sends.
async fn shutdown() {
    let interrupt = async {
        drop(tokio::signal::ctrl_c().await);
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signals) => {
                signals.recv().await;
            }
            // why: a handler that cannot be installed must not become a shutdown that fires
            // immediately. Never resolving leaves `SIGTERM` on its default disposition, which
            // is the behaviour this had before — degraded, but not a server that exits at
            // startup.
            Err(error) => {
                eprintln!("memberberry: cannot handle SIGTERM ({error}); it will not flush");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
    println!("\nmemberberry: shutting down");
}

/// The design-token contract (SPEC §20.1), compiled into the binary.
///
/// why: `include_str!` rather than a second copy of the values. These pages are a separate
/// *render* path from the app (§17.2) and carry no external assets on purpose, but they are
/// not a separate *design system* — one file declares the tokens and both sides reference
/// them, so the two cannot drift apart. The cost is a few KB of inline CSS per page, which
/// is the right trade for a read-only fallback that must render with no network round trips.
const TOKENS: &str = include_str!("../../../web/src/shell/tokens.css");

/// Fixed namespace rules shared with the rich editor and portable note exports.
const NOTE_FORMAT: &str = include_str!("../../../web/src/editor/note-format.css");

/// The product lockup in every server-rendered header.
///
/// why: a drawn mark rather than the uppercase letter-spaced wordmark this replaces, and
/// `currentColor` rather than a fill — these pages are themed by the same contract the
/// application is (§20.1), so the mark has to follow `--accent-primary` into a dark theme
/// like everything else does.
const BRAND: &str = "<a class=\"mb-brand\" href=\"/\"><svg class=\"mb-brand-mark\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.6\" stroke-linecap=\"round\" stroke-linejoin=\"round\" aria-hidden=\"true\"><path d=\"M5.5 5.5A2.5 2.5 0 0 1 8 3h10.5v18H8a2.5 2.5 0 0 1-2.5-2.5z\" /><path d=\"M9.5 3v18\" /></svg><span>Memberberry</span></a>";

/// The mark on a note row. Drawn, for the reason the brand is: `\u{25A4}` is a box-drawing
/// character standing in for a document, at whatever size the platform font gives it.
const NOTE_MARK: &str = "<svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.6\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><path d=\"M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8z\" /><path d=\"M14 3v5h5\" /><path d=\"M9 13h6\" /><path d=\"M9 17h4\" /></svg>";

/// Rules for the server-rendered pages. Colour, type, spacing and radii come from `TOKENS`;
/// `scripts/token-check.py` fails the build on a literal colour or an undeclared token.
const STYLE: &str = "\
*{box-sizing:border-box}\
body{margin:0;min-height:100dvh;background:var(--surface-canvas);color:var(--text-primary);font:var(--text-md)/var(--leading-body) var(--font-body)}\
header{display:flex;align-items:center;justify-content:space-between;gap:var(--space-6);min-height:var(--topbar-height);padding:0 var(--space-5);border-bottom:1px solid var(--border-subtle);background:var(--surface-canvas)}\
.mb-brand{display:inline-flex;align-items:center;gap:var(--space-4);min-height:var(--touch-target-min);color:var(--text-primary);font:var(--weight-medium) var(--text-sm)/var(--leading-flat) var(--font-ui);text-decoration:none}\
.mb-brand-mark{flex:0 0 auto;width:var(--space-6);height:var(--space-6);color:var(--accent-primary)}\
main{max-width:var(--editor-measure);margin:0 auto;padding:var(--space-9) var(--space-7)}\
h1,h2,h3,h4,h5,h6{line-height:var(--leading-snug);margin:var(--space-8) 0 var(--space-5);letter-spacing:var(--tracking-display)}\
.mb-page-title{margin-top:0;font:var(--weight-medium) var(--text-2xl)/var(--leading-display) var(--font-title)}\
a{color:var(--accent-primary)}\
.mb-button{display:inline-flex;align-items:center;justify-content:center;gap:var(--space-3);min-height:var(--touch-target-min);padding:0 var(--space-6);border:1px solid var(--accent-primary);border-radius:var(--radius-sm);color:var(--presence-label);background:var(--accent-primary);font:var(--weight-medium) var(--text-sm)/var(--leading-flat) var(--font-ui);text-decoration:none;cursor:pointer}\
.mb-button:hover{background:color-mix(in srgb,var(--text-primary) 14%,var(--accent-primary))}\
.mb-quiet{border-color:var(--border-subtle);color:var(--text-muted);background:var(--surface-note)}\
.mb-quiet:hover{border-color:var(--accent-primary);color:var(--accent-primary);background:var(--surface-note)}\
.mb-actions{display:flex;flex-wrap:wrap;align-items:center;gap:var(--space-4);margin:var(--space-8) 0 0}\
.mb-action{display:inline-flex;align-items:center;text-decoration:none}\
.mb-empty code{overflow-wrap:anywhere}\
.mb-vaults-head{display:flex;flex-wrap:wrap;align-items:center;justify-content:space-between;gap:var(--space-5);margin:0 0 var(--space-8)}\
.mb-vaults-head p{margin:0;color:var(--text-muted);font:var(--text-sm)/var(--leading-snug) var(--font-ui)}\
.mb-vaults-head .mb-actions{margin:0}\
.mb-vault-group{margin:0 0 var(--space-8)}\
.mb-vault-group{padding:var(--space-6) 0 0;border-top:1px solid var(--border-subtle)}\
.mb-group-head{display:flex;flex-wrap:wrap;align-items:center;gap:var(--space-4) var(--space-5);margin:0 0 var(--space-6)}\
.mb-group-mark{display:grid;place-items:center;flex:0 0 auto;width:var(--space-8);height:var(--space-8);border-radius:var(--radius-md);color:var(--text-muted);background:var(--surface-raised)}\
.mb-group-mark svg{width:var(--icon-size);height:var(--icon-size)}\
.mb-group-id{display:flex;flex:1 1 12rem;flex-direction:column;gap:var(--space-1);min-width:0}\
.mb-group-title{display:flex;flex-wrap:wrap;align-items:center;gap:var(--space-3);margin:0;overflow-wrap:anywhere;font:var(--weight-medium) var(--text-md)/var(--leading-snug) var(--font-ui)}\
.mb-group-sub{margin:0;overflow-wrap:anywhere;color:var(--text-muted);font:var(--text-xs)/var(--leading-snug) var(--font-ui)}\
.mb-group-actions{display:flex;flex-wrap:wrap;align-items:center;gap:var(--space-3)}\
.mb-group-actions form{display:contents}\
.mb-group-alert{margin:calc(-1 * var(--space-3)) 0 var(--space-6);padding:var(--space-4) var(--space-5);border-left:var(--space-1) solid var(--state-warning);border-radius:var(--radius-sm);color:var(--text-primary);background:var(--surface-raised);font:var(--text-sm)/var(--leading-snug) var(--font-ui)}\
.mb-small{min-height:var(--control-height);padding:0 var(--space-5);font-size:var(--text-xs)}\
.mb-danger{border-color:var(--state-danger);color:var(--state-danger);background:var(--surface-note)}\
.mb-danger:hover{color:var(--state-danger);background:color-mix(in srgb,var(--state-danger) 14%,var(--surface-note))}\
.mb-vault-warn{display:inline-flex;align-items:center;gap:var(--space-2);color:var(--state-warning);font:var(--weight-medium) var(--text-xs)/var(--leading-snug) var(--font-ui)}\
.mb-vault-warn::before{content:'';width:.4rem;height:.4rem;border-radius:var(--radius-round);background:currentColor}\
.mb-modal{position:fixed;inset:0;z-index:10;display:grid;place-items:center;padding:var(--space-6);overflow-y:auto}\
.mb-modal-backdrop{position:fixed;inset:0;background:color-mix(in srgb,var(--surface-canvas) 72%,transparent);backdrop-filter:blur(3px)}\
.mb-dialog{position:relative;display:flex;flex-direction:column;gap:var(--space-5);width:min(30rem,100%);padding:var(--space-8) var(--space-7) var(--space-7);border:1px solid var(--border-subtle);border-radius:var(--radius-lg);background:var(--surface-note);box-shadow:var(--shadow-lg)}\
.mb-dialog h2{margin:0;font:var(--weight-medium) var(--text-xl)/var(--leading-snug) var(--font-title);overflow-wrap:anywhere}\
.mb-dialog p{margin:0;font:var(--text-sm)/var(--leading-body) var(--font-ui)}\
.mb-dialog form{display:flex;flex-direction:column;gap:var(--space-5)}\
.mb-dialog .mb-dialog-quiet{color:var(--text-muted)}\
.mb-dialog-icon{display:grid;place-items:center;width:var(--space-9);height:var(--space-9);border-radius:var(--radius-round);color:var(--state-warning);background:color-mix(in srgb,var(--state-warning) 16%,var(--surface-note))}\
.mb-dialog[data-tone=danger] .mb-dialog-icon{color:var(--state-danger);background:color-mix(in srgb,var(--state-danger) 16%,var(--surface-note))}\
.mb-dialog-icon svg{width:var(--icon-size);height:var(--icon-size)}\
.mb-dialog-actions{display:flex;flex-wrap:wrap;justify-content:flex-end;gap:var(--space-4);margin-top:var(--space-3)}\
.mb-unsent{display:flex;flex-direction:column;gap:var(--space-2);max-height:12rem;margin:0;padding:var(--space-3);overflow-y:auto;border:1px solid var(--border-subtle);border-radius:var(--radius-md);background:var(--surface-sunken);list-style:none}\
.mb-unsent li{display:flex;flex-direction:column;gap:var(--space-1);padding:var(--space-3) var(--space-4)}\
.mb-unsent-path{overflow-wrap:anywhere;font:var(--weight-medium) var(--text-sm)/var(--leading-snug) var(--font-ui)}\
.mb-unsent-why{color:var(--text-muted);font:var(--text-xs)/var(--leading-snug) var(--font-ui)}\
.mb-confirm{color:var(--text-muted);font:var(--weight-medium) var(--text-sm)/var(--leading-snug) var(--font-ui)}\
.mb-confirm input{min-height:var(--touch-target-min);padding:var(--space-4) var(--space-5);border:1px solid var(--border-subtle);border-radius:var(--radius-sm);color:var(--text-primary);background:var(--surface-sunken);font:var(--text-md)/var(--leading-flat) var(--font-ui)}\
.mb-confirm input:focus-visible,.mb-modal .mb-button:focus-visible{outline:var(--focus-ring-width) solid var(--focus-ring);outline-offset:var(--focus-ring-offset)}\
.mb-under{min-height:100%}\
.mb-badge{display:inline-flex;align-items:center;gap:var(--space-2);padding:var(--space-2) var(--space-4);border-radius:999px;background:var(--surface-raised);font:var(--weight-medium) var(--text-2xs)/var(--leading-flat) var(--font-ui);letter-spacing:normal;text-transform:none}\
.mb-badge::before{content:'';flex:none;width:.45rem;height:.45rem;border-radius:var(--radius-round);background:currentColor}\
.mb-badge[data-state=online]{color:var(--accent-primary)}\
.mb-badge[data-state=offline]{color:var(--state-warning)}\
.mb-vault-grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(15rem,1fr));gap:var(--space-5);margin:0;padding:0;list-style:none}\
.mb-vault-grid li{display:flex}\
.mb-vault-card{display:flex;flex:1;align-items:center;gap:var(--space-5);min-height:var(--touch-target-min);padding:var(--space-5) var(--space-6);border:1px solid var(--border-subtle);border-radius:var(--radius-lg);color:var(--text-primary);background:var(--surface-note);text-decoration:none;box-shadow:var(--shadow-sm)}\
.mb-vault-card:hover{border-color:var(--accent-primary);background:var(--surface-raised)}\
.mb-vault-card:focus-visible,.mb-vault-connect:focus-visible{outline:var(--focus-ring-width) solid var(--focus-ring);outline-offset:var(--focus-ring-offset)}\
.mb-vault-mono{display:grid;place-items:center;flex:0 0 auto;width:var(--space-9);height:var(--space-9);border-radius:var(--radius-md);color:var(--accent-primary);background:color-mix(in srgb,var(--accent-primary) 16%,var(--surface-raised));font:var(--weight-bold) var(--text-lg)/var(--leading-flat) var(--font-title)}\
.mb-vault-text{display:flex;flex-direction:column;gap:var(--space-1);min-width:0}\
.mb-vault-name{font:var(--weight-medium) var(--text-md)/var(--leading-snug) var(--font-ui);overflow-wrap:anywhere}\
.mb-vault-meta{color:var(--text-muted);font:var(--text-xs)/var(--leading-snug) var(--font-ui)}\
.mb-vault-connect{display:flex;flex-direction:column;gap:var(--space-2);padding:var(--space-6);border:1px dashed var(--border-subtle);border-radius:var(--radius-lg);color:var(--text-primary);text-decoration:none}\
.mb-vault-connect span{color:var(--text-muted);font:var(--text-sm)/var(--leading-snug) var(--font-ui)}\
.mb-vault-connect:hover{border-color:var(--accent-primary)}\
.mb-note-list{margin:var(--space-6) 0 0;padding:0;list-style:none}\
.mb-note-list li{padding:0;border:0}\
.mb-note-list a{display:flex;align-items:center;gap:var(--space-5);min-height:var(--touch-target-min);padding:var(--space-4) var(--space-5);border-radius:var(--radius-md);color:var(--text-primary);text-decoration:none}\
.mb-note-list a:hover,.mb-menu nav a:hover{background:var(--surface-hover)}\
.mb-note-icon{display:grid;place-items:center;flex-shrink:0;width:var(--space-8);height:var(--space-8);border-radius:var(--radius-sm);color:var(--accent-primary);background:var(--surface-raised)}\
.mb-note-icon svg{width:var(--icon-size);height:var(--icon-size)}\
.mb-note-info{display:flex;flex-direction:column;gap:var(--space-1);min-width:0;overflow-wrap:anywhere}\
.mb-note-name{font:var(--weight-medium) var(--text-sm)/var(--leading-snug) var(--font-ui)}\
.mb-note-folder{font:var(--text-xs)/var(--leading-snug) var(--font-ui);color:var(--text-muted)}\
.mb-note-arrow{margin-left:auto;color:var(--text-muted)}\
.mb-auth main{display:grid;align-content:center;gap:var(--space-6);width:min(26rem,100%);min-height:calc(100dvh - var(--topbar-height) - var(--space-9))}\
.mb-auth .mb-page-title{text-align:center}\
.mb-auth .mb-form{width:100%;max-width:none;margin:0}\
.mb-provider .mb-button{width:100%}\
.mb-or{margin:0;text-align:center}\
.mb-auth .mb-count,.mb-auth .mb-empty{text-align:center}\
.mb-form{display:flex;flex-direction:column;gap:var(--space-6);max-width:26rem;margin:var(--space-7) 0;padding:var(--space-7);border:1px solid var(--border-subtle);border-radius:var(--radius-lg);background:var(--surface-note);box-shadow:var(--shadow-md)}\
.mb-field{display:flex;flex-direction:column;gap:var(--space-3)}\
.mb-field label{color:var(--text-muted);font:var(--weight-medium) var(--text-sm)/var(--leading-snug) var(--font-ui)}\
.mb-form input{min-height:var(--touch-target-min);padding:var(--space-4) var(--space-5);border:1px solid var(--border-subtle);border-radius:var(--radius-sm);color:var(--text-primary);background:var(--surface-sunken);font:var(--text-md)/var(--leading-flat) var(--font-ui)}\
.mb-form input:focus-visible,.mb-button:focus-visible{outline:var(--focus-ring-width) solid var(--focus-ring);outline-offset:var(--focus-ring-offset)}\
.mb-form-error{margin:0;color:var(--state-danger);font:var(--weight-medium) var(--text-sm)/var(--leading-snug) var(--font-ui)}\
.mb-library main{max-width:64rem;padding-top:var(--space-7)}\
.mb-library-back{display:inline-flex;align-items:center;gap:var(--space-3);min-height:var(--touch-target-min);color:var(--text-muted);font:var(--text-sm)/var(--leading-snug) var(--font-ui);text-decoration:none}\
.mb-library-back:hover{color:var(--accent-primary)}\
.mb-library-caption{margin:var(--space-6) 0 var(--space-3);color:var(--text-muted);font:var(--weight-bold) var(--text-2xs)/var(--leading-flat) var(--font-ui);letter-spacing:var(--tracking-wide);text-transform:uppercase}\
.mb-library .mb-page-title{margin-bottom:var(--space-8);overflow-wrap:anywhere;font-size:var(--text-display)}\
.mb-menu{position:relative;font:var(--text-sm)/var(--leading-snug) var(--font-ui)}\
.mb-menu summary{display:flex;align-items:center;gap:var(--space-3);min-height:var(--control-height);padding:0 var(--space-4);border-radius:var(--radius-sm);color:var(--text-muted);cursor:pointer;list-style:none}\
.mb-menu summary:hover{color:var(--text-primary);background:var(--surface-hover)}\
.mb-menu summary::after{content:'▾'}\
.mb-menu nav{position:absolute;right:0;top:calc(100% + var(--space-3));z-index:2;min-width:12rem;padding:var(--space-3);border:1px solid var(--border-subtle);border-radius:var(--radius-md);background:var(--surface-note);box-shadow:var(--shadow-md)}\
.mb-menu nav a{display:flex;align-items:center;min-height:var(--touch-target-min);padding:0 var(--space-4);border-radius:var(--radius-sm);color:var(--text-primary);text-decoration:none}\
.mb-library :is(a,summary):focus-visible{outline:var(--focus-ring-width) solid var(--focus-ring);outline-offset:var(--focus-ring-offset)}\
.mb-library-toolbar{display:flex;align-items:flex-start;justify-content:space-between;gap:var(--space-6);padding-bottom:var(--space-5);border-bottom:1px solid var(--border-subtle)}\
.mb-library-toolbar h2{margin:0;font:var(--weight-medium) var(--text-lg)/var(--leading-snug) var(--font-ui)}\
.mb-library-toolbar .mb-count{margin:var(--space-3) 0 0}\
.mb-create{width:min(22rem,65%)}\
.mb-create summary{display:flex;align-items:center;gap:var(--space-3);width:fit-content;min-height:var(--touch-target-min);margin-left:auto;padding:0 var(--space-5);border:1px solid var(--accent-primary);border-radius:var(--radius-sm);color:var(--presence-label);background:var(--accent-primary);font:var(--weight-medium) var(--text-sm)/var(--leading-flat) var(--font-ui);cursor:pointer;list-style:none}\
.mb-create summary::before{content:'+';font-size:var(--text-md)}\
.mb-create[open] summary::before{content:'−'}\
.mb-library summary::-webkit-details-marker{display:none}\
.mb-create .mb-form{max-width:none;margin:var(--space-5) 0 0;padding:var(--space-5);gap:var(--space-5);box-shadow:none}\
.mb-create input{width:100%;min-width:0}\
.mb-count,.mb-breadcrumb,.mb-empty{color:var(--text-muted);font:var(--text-xs)/var(--leading-snug) var(--font-ui)}\
.mb-breadcrumb{display:block;margin-bottom:var(--space-5)}\
code{padding:.1em .35em;border-radius:var(--radius-sm);background:var(--surface-sunken);font-family:var(--font-mono);font-size:.9em;overflow-wrap:anywhere}\
pre{padding:var(--space-6);border-radius:var(--radius-md);background:var(--surface-sunken);overflow-x:auto;font:var(--text-sm)/var(--leading-body) var(--font-mono)}\
pre code{padding:0;background:none;font-size:inherit}\
.mb-code-block{margin:var(--space-6) 0}\
.mb-code-block pre{margin:0}\
.mb-code-caption{margin:var(--space-2) 0 0;color:var(--text-muted);font:var(--text-sm)/var(--leading-snug) var(--font-body)}\
blockquote{margin:var(--space-6) 0;padding:var(--space-2) 0 var(--space-2) var(--space-6);border-left:3px solid var(--border-subtle);color:var(--text-muted)}\
table{width:100%;margin:var(--space-6) 0;border-collapse:collapse}\
th,td{padding:var(--space-3) var(--space-4);border:1px solid var(--border-subtle);text-align:left}\
hr{margin:var(--space-8) 0;border:0;border-top:1px solid var(--border-subtle)}\
img{max-width:100%;height:auto}\
ul,ol{padding-left:var(--space-7)}\
.mb-task-list{padding-left:var(--space-2);list-style:none}\
.mb-task-done{color:var(--text-muted);text-decoration:line-through}\
.mb-task-cancelled{color:var(--text-muted);text-decoration:line-through;opacity:.7}\
.mb-task p{display:inline}\
.mb-tag{color:var(--accent-primary);font-size:.9em}\
.mb-callout{margin:var(--space-6) 0;padding:var(--space-5) var(--space-6);border:1px solid var(--border-subtle);border-left:3px solid var(--accent-primary);border-radius:var(--radius-md);background:var(--surface-note)}\
.mb-callout-title{font-weight:var(--weight-bold);text-transform:capitalize}\
.mb-math,.mb-math-block{font-family:var(--font-mono)}\
.mb-math-block{display:block;margin:var(--space-6) 0;text-align:center}\
@media(max-width:767px){main{padding:var(--space-7) var(--space-5)}header{padding:0 var(--space-4)}.mb-library main{padding:var(--space-5)}.mb-library-toolbar{flex-wrap:wrap}.mb-create{width:auto;max-width:100%}.mb-create[open]{width:100%}.mb-create[open] summary{margin-left:0}}\
";

#[cfg(test)]
mod tick_tests {
    use super::{TickChanges, tick_changes};
    use crate::watch::Changes;
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    fn only(paths: &[&str]) -> Changes {
        Changes::Only(paths.iter().map(PathBuf::from).collect::<BTreeSet<_>>())
    }

    // Regression: the 5 s sync recovery sweep leaked into the index as `All`, so every five
    // seconds the index walked and stamped all 10 000 notes and, until `publish` learned to
    // skip unchanged content, rebuilt every zone segment under the index lock. On the perf
    // vault that rebuild took longer than the interval, so the lock was never free.
    #[test]
    fn the_sync_recovery_sweep_does_not_reconcile_the_whole_index() {
        assert_eq!(
            tick_changes(only(&["/v/notes/A.md"]), true, false),
            TickChanges {
                sync: Changes::All,
                index: only(&["/v/notes/A.md"]),
            }
        );
    }

    #[test]
    fn a_quiet_recovery_tick_leaves_the_index_nothing_to_do() {
        assert!(tick_changes(only(&[]), true, false).index.is_empty());
    }

    #[test]
    fn the_index_sweep_reconciles_the_whole_vault() {
        assert_eq!(tick_changes(only(&[]), false, true).index, Changes::All);
    }

    #[test]
    fn a_watcher_overflow_reconciles_the_whole_index() {
        assert_eq!(tick_changes(Changes::All, false, false).index, Changes::All);
    }

    #[test]
    fn an_ordinary_tick_hands_both_passes_the_watcher_report() {
        assert_eq!(
            tick_changes(only(&["/v/notes/A.md"]), false, false),
            TickChanges {
                sync: only(&["/v/notes/A.md"]),
                index: only(&["/v/notes/A.md"]),
            }
        );
    }
}

#[cfg(test)]
mod clip_tests {
    use super::{
        ClipBudget, MAX_CLIPS_PER_MINUTE, MAX_SHARE_REQUESTS_PER_IP_PER_MINUTE, allow_ip_request,
        clip_name_from_text, clip_path,
    };

    #[test]
    fn clip_budget_starts_full_and_resets_after_its_window() {
        let mut budget = ClipBudget::new();
        for _ in 0..MAX_CLIPS_PER_MINUTE {
            assert!(budget.allow());
        }
        assert!(!budget.allow());
        budget.window -= std::time::Duration::from_secs(60);
        assert!(budget.allow());
    }

    #[test]
    fn generated_clip_names_are_bounded_sanitized_and_always_markdown() {
        let source = reqwest::Url::parse("https://example.com/").ok();
        assert_eq!(
            clip_path(None, None, source.as_ref()),
            "Clips/example-com.md"
        );
        assert_eq!(
            clip_path(Some("/"), Some("  ***  "), None),
            "Shared clip.md"
        );
        assert_eq!(clip_name_from_text(&"a".repeat(100)).len(), 80);
    }

    #[test]
    fn share_ip_budget_refuses_the_next_request_and_expires_old_windows() {
        let mut budgets = std::collections::HashMap::new();
        let peer = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let now = std::time::Instant::now();
        for _ in 0..MAX_SHARE_REQUESTS_PER_IP_PER_MINUTE {
            assert!(allow_ip_request(&mut budgets, peer, now));
        }
        assert!(!allow_ip_request(&mut budgets, peer, now));
        assert!(allow_ip_request(
            &mut budgets,
            peer,
            now + std::time::Duration::from_secs(61)
        ));
    }
}
