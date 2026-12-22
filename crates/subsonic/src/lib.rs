//! A Subsonic or OpenSubsonic server, such as Navidrome, as a music source: the library and
//! its libraries, smart playlists, lyrics, and streams the server converts on request.

pub mod auth;
mod client;
mod lyrics;
mod playback;
mod wire;

use std::sync::Arc;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use music::features::{
    ArtistBios, CollectionRadio, Downloads, Keeps, PlainDownloads, Playcounts, PlaylistArrival,
    PlaylistCovers, PlaylistOrder, PlaylistVisibility, Radio, RadioStations, ServerShares,
    SmartPlaylists, Transcodes,
};
use music::{
    Arrival, Catalog, Connection, ConnectionAuth, Features, Libraries, Library, MusicApi as _,
    MusicProvider, PlaybackFactory, ProviderSession, RadioSeed, ServerAuth, Shape, SignIn,
    credentials,
};

pub use client::SubsonicClient;
pub use lyrics::SubsonicLyrics;

/// The name the provider and its lyrics source go by. It is saved in settings and in the lyrics
/// cache, so it must not change.
pub(crate) const NAME: &str = "Subsonic";
/// The slug of the provider and of its first account.
pub(crate) const SLUG: &str = "subsonic";

/// The collections `getSimilarSongs` takes the id of. A playlist is not one, so its radio is
/// blended from the radios of its songs.
const RADIO_SEEDS: &[RadioSeed] = &[RadioSeed::Album, RadioSeed::Artist];

/// One account on a Subsonic server. The first account goes by the provider's own slug, and
/// every further one by a slug of its own, which also names the folder its sign-in is kept in.
pub struct SubsonicProvider {
    slug: &'static str,
}

impl SubsonicProvider {
    pub fn new() -> Self {
        Self { slug: SLUG }
    }

    /// A smaller copy of a Subsonic cover that still covers `edge` physical pixels, for the
    /// artwork cache. `None` for a url no Subsonic server handed out through this client.
    pub fn thumbnail_at(cover: &str, edge: u32) -> Option<String> {
        client::thumbnail_at(cover, edge)
    }

    /// The account kept under `slug`, one of the provider's further accounts.
    fn slot(slug: &'static str) -> Self {
        Self { slug }
    }

    /// Signs in to `server` with `auth` and keeps the sign-in under `slug`. An empty password or
    /// API key reuses the one kept for `slug`, which is how an edit changes the address or the
    /// name alone. While the server and credentials stay the same the kept libraries and cover
    /// signature stay too, so covers keep their urls. When signing in with an API key on a server
    /// that implements `tokenInfo`, the associated username is stored too.
    async fn connect(
        slug: &'static str,
        server: String,
        auth: ServerAuth,
        name: Option<String>,
    ) -> Result<ProviderSession> {
        let server = auth::normalize_server(&server)?;
        let kept = auth::load(slug);
        let name = name
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty());

        let (stored_auth, same) = match auth {
            ServerAuth::Password { username, password } => {
                if username.trim().is_empty() {
                    anyhow::bail!("the subsonic username is empty");
                }
                let password = match (password.is_empty(), &kept) {
                    (
                        true,
                        Some(auth::Credentials {
                            auth: auth::StoredAuth::Password { password, .. },
                            ..
                        }),
                    ) => password.clone(),
                    (true, _) => anyhow::bail!("the subsonic password is empty"),
                    (false, _) => password,
                };
                let same = kept.filter(|kept| {
                    kept.server == server
                        && matches!(
                            &kept.auth,
                            auth::StoredAuth::Password {
                                username: kept_user,
                                password: kept_pass,
                                ..
                            } if kept_user == &username && kept_pass == &password
                        )
                });
                let signature = same
                    .as_ref()
                    .and_then(|kept| match &kept.auth {
                        auth::StoredAuth::Password { signature, .. } => signature.clone(),
                        auth::StoredAuth::ApiKey { .. } => None,
                    })
                    .unwrap_or_else(|| auth::sign(&username, &password));
                (
                    auth::StoredAuth::Password {
                        username,
                        password,
                        signature: Some(signature),
                    },
                    same,
                )
            }
            ServerAuth::ApiKey(api_key) => {
                let api_key = api_key.trim().to_owned();
                let api_key = match (api_key.is_empty(), &kept) {
                    (
                        true,
                        Some(auth::Credentials {
                            auth: auth::StoredAuth::ApiKey { api_key, .. },
                            ..
                        }),
                    ) => api_key.clone(),
                    (true, _) => anyhow::bail!("the subsonic api key is empty"),
                    (false, _) => api_key,
                };
                let same = kept.filter(|kept| {
                    kept.server == server
                        && matches!(
                            &kept.auth,
                            auth::StoredAuth::ApiKey { api_key: kept_key, .. }
                                if kept_key == &api_key
                        )
                });
                let username = same
                    .as_ref()
                    .and_then(|kept| kept.username().map(str::to_owned));
                (auth::StoredAuth::ApiKey { api_key, username }, same)
            }
        };

        let libraries = same.map_or_else(Vec::new, |kept| kept.libraries);
        let library_ids: Vec<i64> = libraries.iter().map(|library| library.id).collect();
        let mut credentials = auth::Credentials {
            server,
            auth: stored_auth,
            name,
            library: None,
            libraries,
        };
        let mut client = SubsonicClient::from_credentials(&credentials, library_ids)?;
        let mut profile = client
            .profile()
            .await
            .context("cannot reach the subsonic server")?;
        if let auth::StoredAuth::ApiKey { username, .. } = &mut credentials.auth
            && let Some(resolved) = client.resolve_username().await
        {
            if username.as_deref() != Some(resolved.as_str()) {
                client.set_username(resolved.clone());
                profile = wire::profile(resolved.clone());
            }
            *username = Some(resolved);
        }
        auth::store(slug, &credentials)?;
        Ok(Self::session(client, profile).await)
    }

    async fn session(client: SubsonicClient, profile: music::UserProfile) -> ProviderSession {
        let covers = client.takes_playlist_covers().await;
        let smart = client.takes_smart_playlists().await;
        let shares = client.takes_shares().await;
        let api = Arc::new(client.clone());
        ProviderSession {
            profile,
            features: features(&api, covers, smart, shares),
            api,
            playback: playback::factory(client),
            shape: Shape::Catalog(Catalog::Fixed),
            authenticated: true,
        }
    }

    async fn restore_stored(slug: &'static str) -> Result<Option<ProviderSession>> {
        let Some(mut remembered) = auth::load(slug) else {
            return Ok(None);
        };
        if let auth::StoredAuth::Password {
            username,
            password,
            signature,
        } = &mut remembered.auth
            && signature.is_none()
        {
            *signature = Some(auth::sign(username, password));
            if let Err(error) = auth::store(slug, &remembered) {
                log::warn!("subsonic: cannot keep the cover signature: {error:#}");
            }
        }
        let library_ids: Vec<i64> = remembered
            .libraries
            .iter()
            .map(|library| library.id)
            .collect();
        let mut client = SubsonicClient::from_credentials(&remembered, library_ids)?;
        match client.profile().await {
            Ok(mut profile) => {
                if let auth::StoredAuth::ApiKey { username, .. } = &mut remembered.auth
                    && username.is_none()
                    && let Some(resolved) = client.resolve_username().await
                {
                    client.set_username(resolved.clone());
                    profile = wire::profile(resolved.clone());
                    *username = Some(resolved);
                    if let Err(error) = auth::store(slug, &remembered) {
                        log::warn!("subsonic: cannot keep the resolved username: {error:#}");
                    }
                }
                Ok(Some(Self::session(client, profile).await))
            }
            Err(error) if music::trouble::offline(&format!("{error:#}")) => Err(error),
            Err(error) => {
                log::warn!("subsonic: the stored session is no longer usable: {error:#}");
                Ok(None)
            }
        }
    }
}

/// What a Subsonic account offers. Playlist covers, smart playlists and share links depend on
/// the server, so the sign-in asks it first and passes the answers in. A playlist entry carries
/// only the date its song reached the library, and an added song goes to the end, so playlists
/// sort by Date added through their order.
fn features(client: &Arc<SubsonicClient>, covers: bool, smart: bool, shares: bool) -> Features {
    Features::default()
        .fact(ArtistBios)
        .with::<dyn Radio>(client.clone())
        .with::<dyn CollectionRadio>(client.clone())
        .with::<dyn PlaylistOrder>(client.clone())
        .with::<dyn PlaylistVisibility>(client.clone())
        .fact(PlaylistArrival(Arrival::OldestFirst))
        .with::<dyn RadioStations>(client.clone())
        .with_if::<dyn PlaylistCovers>(covers, || client.clone())
        .with_if::<dyn SmartPlaylists>(smart, || client.clone())
        .with_if::<dyn ServerShares>(shares, || client.clone())
        .fact(Playcounts)
        .fact(Transcodes)
        .fact(Keeps)
        .fact(Downloads)
        .fact(PlainDownloads)
}

/// The libraries the stored account reads, empty when it reads the whole server. The picker
/// names the choice from this before the server is asked anything.
fn selected_libraries(slug: &str) -> Vec<Library> {
    auth::load(slug).map_or_else(Vec::new, |remembered| remembered.libraries)
}

/// Every library the stored server offers the account, for the settings picker, and whether
/// the server reads several of them at once.
async fn libraries(slug: &str) -> Result<Libraries> {
    let remembered = auth::load(slug).context("no subsonic account is stored")?;
    let client = SubsonicClient::from_credentials(&remembered, Vec::new())?;
    let (all, several) = tokio::join!(client.music_folders(), client.reads_several_folders());
    Ok(Libraries { all: all?, several })
}

/// Points the stored account at some libraries, or back at the whole server when `libraries`
/// is empty. This only persists the choice: the live session rebuilds itself to apply it, so no
/// request in flight changes scope under the user.
fn select_libraries(slug: &str, libraries: Vec<Library>) -> Result<()> {
    let mut remembered = auth::load(slug).context("no subsonic account is stored")?;
    remembered.libraries = libraries;
    auth::store(slug, &remembered)
}

impl Default for SubsonicProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl MusicProvider for SubsonicProvider {
    fn name(&self) -> &'static str {
        NAME
    }

    fn slug(&self) -> &'static str {
        self.slug
    }

    fn kind(&self) -> &'static str {
        SLUG
    }

    fn keeps_several(&self) -> bool {
        true
    }

    fn spare(&self) -> Option<Arc<dyn MusicProvider>> {
        Some(Arc::new(Self::slot(credentials::fresh(SLUG))))
    }

    fn siblings(&self) -> Vec<Arc<dyn MusicProvider>> {
        match self.slug == SLUG {
            true => credentials::slots(SLUG)
                .into_iter()
                .map(|slug| Arc::new(Self::slot(slug)) as Arc<dyn MusicProvider>)
                .collect(),
            false => Vec::new(),
        }
    }

    fn has_libraries(&self) -> bool {
        true
    }

    fn chosen_libraries(&self) -> Vec<Library> {
        selected_libraries(self.slug)
    }

    async fn libraries(&self) -> Result<Libraries> {
        libraries(self.slug).await
    }

    fn choose_libraries(&self, libraries: Vec<Library>) -> Result<()> {
        select_libraries(self.slug, libraries)
    }

    fn sign_in_options(&self) -> Vec<SignIn> {
        vec![SignIn::Credentials {
            server: String::new(),
            auth: ServerAuth::Password {
                username: String::new(),
                password: String::new(),
            },
            name: None,
        }]
    }

    fn stored(&self) -> bool {
        auth::load(self.slug).is_some()
    }

    fn location(&self) -> Option<String> {
        auth::load(self.slug).map(|credentials| credentials.server)
    }

    fn connection(&self) -> Option<Connection> {
        auth::load(self.slug).map(|credentials| Connection {
            auth: match credentials.auth {
                auth::StoredAuth::Password { username, .. } => {
                    ConnectionAuth::Password { username }
                }
                auth::StoredAuth::ApiKey { .. } => ConnectionAuth::ApiKey,
            },
            server: credentials.server,
            name: credentials.name,
        })
    }

    fn api_key_sign_in(&self) -> bool {
        true
    }

    /// The name the user gave the connection, else the username, or the server's host when an
    /// API key account has no known username.
    fn account_name(&self) -> Option<String> {
        auth::load(self.slug).map(|credentials| {
            let username = credentials.username().map(str::to_owned);
            credentials
                .name
                .or(username)
                .or_else(|| host_of(&credentials.server))
                .unwrap_or_else(|| NAME.to_owned())
        })
    }

    /// The configured server's host, since a self-hosted library has no address in common with
    /// anyone else's.
    fn reach(&self) -> Option<String> {
        let server = auth::load(self.slug)?.server;
        host_of(&server)
    }

    fn offline_playback(&self) -> Option<Arc<dyn PlaybackFactory>> {
        let remembered = auth::load(self.slug)?;
        let library_ids: Vec<i64> = remembered
            .libraries
            .iter()
            .map(|library| library.id)
            .collect();
        let client = SubsonicClient::from_credentials(&remembered, library_ids)
            .inspect_err(|error| log::warn!("subsonic: cannot build an offline client: {error:#}"))
            .ok()?;
        Some(playback::factory(client))
    }

    async fn restore(&self) -> Result<Option<ProviderSession>> {
        Self::restore_stored(self.slug).await
    }

    async fn sign_in(
        &self,
        method: SignIn,
        _prompt: music::PromptSink,
        _input: music::InputSource,
    ) -> Result<ProviderSession> {
        let SignIn::Credentials { server, auth, name } = method else {
            anyhow::bail!("subsonic signs in with a server address and credentials")
        };
        Self::connect(self.slug, server, auth, name).await
    }

    fn sign_out(&self) {
        auth::forget(self.slug);
    }
}

/// The host portion of a server url, used as a fallback label when an API key sign-in has no
/// username or connection name.
pub(crate) fn host_of(server: &str) -> Option<String> {
    let host = server.split_once("://").map_or(server, |(_, rest)| rest);
    let host = host.split(['/', ':', '?']).next()?;
    (!host.is_empty()).then(|| host.to_owned())
}
