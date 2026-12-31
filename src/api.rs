//! The few Spotify Web API calls Pebble needs.

use crate::auth::{self, AuthError, Tokens};
use crate::remote::Device;
use crate::soloist::{now_ms, Command, Repeat, State, Upcoming, QUEUE_LIMIT};
use crate::store::{Saved, Store};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

const API: &str = "https://api.spotify.com/v1/";
/// Spotify keeps an unused connection open for longer than this.
const KEEP_CONNECTION: Duration = Duration::from_secs(5 * 60);
const TIMEOUT: Duration = Duration::from_secs(20);
/// Seconds that Pebble waits by itself when Spotify asks for it.
const LONGEST_WAIT: u64 = 15;
/// No wait is taken seriously that is longer than this many seconds.
const LONGEST_BLOCK: u64 = 7 * 24 * 3600;
/// Spotify allows ten search results per request for personal apps.
const SEARCH_PAGE: usize = 10;
/// How many of them there are when the user wants only songs, or only albums.
const SEARCH_PAGES: usize = 3;
const LIST_PAGE: usize = 50;
/// How many songs, artists, albums and playlists show up while all of them do.
const SEARCH_SHARES: [usize; 4] = [5, 3, 4, 4];
/// An artist who made so many of the songs that were found is the best result.
const FAMOUS: usize = 3;
/// How many of the results that were opened Pebble remembers.
const RECENT: usize = 20;
/// Spotify tells for so many songs at once whether the user likes them.
const HEARTS: usize = 40;
/// Spotify lists ten releases of an artist per request; the newest come first.
const RELEASE_PAGE: usize = 10;
const RELEASE_PAGES: usize = 5;
/// Pages of a long list that are asked for at the same time, and the time
/// between two of them: Spotify dislikes bursts.
const PARALLEL: usize = 2;
const PAGE_PAUSE: Duration = Duration::from_millis(200);
/// How long a saved list is trusted before Spotify is asked what changed.
const LIST_FRESH: Duration = Duration::from_secs(2 * 60);
/// How long the saved list of liked songs is good enough for the heart.
const LIKED_FRESH: Duration = Duration::from_secs(60 * 60);
const ARTIST_FRESH: Duration = Duration::from_secs(24 * 3600);
/// So many songs in a row prove that a saved list goes on as before.
const PROOF: usize = 10;
/// How often a list is loaded anew when it changes meanwhile.
const RESTARTS: usize = 2;
/// How many searches are remembered until Pebble ends.
const SEARCHES: usize = 20;
/// How many lists Pebble remembers the last time of.
const PLAYED: usize = 300;
/// The saved list of followed artists.
const FOLLOWED: &str = "followed";
/// Smallest widths that still look sharp in a list and above a list.
const SMALL_COVER: u64 = 60;
const LARGE_COVER: u64 = 200;
const HUGE_COVER: u64 = 600;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Artist {
    /// Empty if Spotify did not say.
    pub id: String,
    pub name: String,
}

impl Artist {
    pub fn new(uri: &str, name: &str) -> Self {
        let id = uri.strip_prefix("spotify:artist:").filter(|id| plain(id)).unwrap_or_default();
        // Tabs and line breaks separate packed artists.
        Artist { id: id.to_owned(), name: name.replace(['\t', '\n'], " ") }
    }
}

/// Puts artists into one text, which takes far less memory in long lists.
pub fn pack(artists: &[Artist]) -> String {
    artists.iter().map(|a| format!("{}\t{}", a.id, a.name)).collect::<Vec<_>>().join("\n")
}

pub fn unpack(packed: &str) -> Vec<Artist> {
    let artist = |(id, name): (&str, &str)| Artist { id: id.to_owned(), name: name.to_owned() };
    packed.split('\n').filter_map(|line| line.split_once('\t')).map(artist).collect()
}

pub fn names(artists: &[Artist]) -> String {
    artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ")
}

/// IDs go into a URL path, so only plain ones are accepted.
pub fn plain(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn checked(id: &str) -> Result<&str, ApiError> {
    if plain(id) {
        Ok(id)
    } else {
        Err(ApiError::NotFound)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Album {
    pub id: String,
    pub name: String,
    pub cover_url: String,
    /// The kind of album, and who made it or when.
    pub details: String,
}

/// What a search shall find.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    All,
    Songs,
    Artists,
    Albums,
    Playlists,
}

/// The kinds in the order they are shown, with Spotify's names for them.
const KINDS: [(Kind, &str); 4] =
    [(Kind::Songs, "track"), (Kind::Artists, "artist"), (Kind::Albums, "album"), (Kind::Playlists, "playlist")];

/// One row of a list.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Song(Track),
    Album(Album),
    Artist(Artist, String),
    Heading(String),
    Playlist(Playlist),
    /// The best result of a search, with a larger cover.
    Top(Box<Item>, String),
    /// Stands above the results of one kind.
    Section(Kind),
}

impl Item {
    fn song(&self) -> Option<&Track> {
        match self {
            Item::Song(track) => Some(track),
            _ => None,
        }
    }

    /// Its whole address at Spotify.
    pub fn uri(&self) -> String {
        match self {
            Item::Album(album) => format!("spotify:album:{}", album.id),
            Item::Artist(artist, _) => format!("spotify:artist:{}", artist.id),
            Item::Playlist(playlist) => format!("spotify:playlist:{}", playlist.id),
            other => other.address().to_owned(),
        }
    }

    /// What tells it apart from all others.
    fn address(&self) -> &str {
        match self {
            Item::Song(track) => &track.uri,
            Item::Album(album) => &album.id,
            Item::Artist(artist, _) => &artist.id,
            Item::Playlist(playlist) => &playlist.id,
            Item::Heading(_) | Item::Top(..) | Item::Section(_) => "",
        }
    }
}

/// What a search found so far.
#[derive(Clone)]
struct Found {
    text: String,
    /// The first page of every kind, as it is shown together.
    all: Vec<Item>,
    /// The results of each of the KINDS, and whether there are no more.
    parts: [(Vec<Item>, bool); 4],
}

/// Whether the user likes songs and albums, as far as Pebble knows.
#[derive(Default)]
struct Hearts {
    /// The IDs of all liked songs, once their list is complete.
    saved: Option<HashSet<Box<str>>>,
    /// What Spotify said about some of them, and when, or what the user changed.
    answers: HashMap<String, (bool, Instant)>,
}

/// What is written above the songs of an album or artist.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Header {
    pub title: String,
    pub cover_url: String,
    pub artists: Vec<Artist>,
    pub year: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Track {
    pub title: String,
    pub artist: String,
    pub artists: Vec<Artist>,
    pub album: String,
    pub album_id: String,
    pub uri: String,
    pub duration_ms: u64,
    /// Place in the full playlist, counting entries that cannot be shown.
    pub position: usize,
    pub cover_url: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub uri: String,
    pub cover_url: String,
    pub large_cover_url: String,
    /// The user may add songs to it.
    pub editable: bool,
    /// Who made it.
    pub by: String,
}

pub enum Start {
    /// Without a position the playlist starts wherever Spotify likes.
    Context {
        uri: String,
        position: Option<usize>,
    },
    Tracks(Vec<String>),
}

#[derive(Clone, Copy, PartialEq)]
enum Method {
    Get,
    Put,
    Post,
    Delete,
}

#[derive(Debug)]
pub enum ApiError {
    SignedOut,
    NotFound,
    Forbidden(String),
    /// The user signed in before Pebble asked for this permission.
    NotPermitted,
    /// Spotify only lists the songs of the user's own playlists.
    NotListed,
    /// Spotify answers no more requests of this kind for so many seconds.
    Busy(u64),
    /// The list became another one while its pages were loading.
    Changed,
    Other(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            ApiError::SignedOut => f.write_str("Please sign in to Spotify again."),
            ApiError::NotPermitted => {
                f.write_str("Spotify needs your permission first. Sign in once more, then add the song again.")
            }
            ApiError::NotFound => f.write_str("Spotify could not find that."),
            ApiError::Changed => f.write_str("The list keeps changing. Open it again in a moment."),
            ApiError::NotListed => f.write_str("Spotify only lists the songs of your own playlists."),
            ApiError::Busy(seconds) => {
                write!(f, "Spotify's limit for requests is reached. Try again in {}.", about(*seconds))
            }
            ApiError::Forbidden(message) | ApiError::Other(message) => f.write_str(message),
        }
    }
}

/// A length of time in words.
fn about(seconds: u64) -> String {
    match seconds {
        0..=90 => "a minute".into(),
        91..=5400 => format!("{} minutes", seconds.div_ceil(60)),
        5401..=129_600 => format!("about {} hours", (seconds + 1800) / 3600),
        _ => format!("about {} days", (seconds + 43_200) / 86_400),
    }
}

pub struct Api {
    agent: ureq::Agent,
    client_file: PathBuf,
    client_id: Mutex<String>,
    tokens: Mutex<Option<Tokens>>,
    store: Store,
    /// The kinds of requests that Spotify does not answer for now, and until
    /// when. Asking all the same would only make it worse, so this is on disk.
    blocked: Mutex<BTreeMap<String, u64>>,
    blocked_file: PathBuf,
    next_page: Mutex<Instant>,
    searches: Mutex<Vec<Found>>,
    hearts: Mutex<Hearts>,
    /// When the user last played which list, in Unix seconds.
    played: Mutex<BTreeMap<String, u64>>,
    played_file: PathBuf,
    /// Where Spotify knows this computer's player.
    here: Mutex<Option<String>>,
    /// Counts the changes Pebble made to saved lists. Holding it keeps them
    /// from being written by somebody else.
    edits: Mutex<u64>,
    /// Spotify refused to name the popular songs of artists.
    no_top_tracks: AtomicBool,
}

impl Api {
    pub fn new(folder: PathBuf) -> Self {
        let client_file = folder.join("client_id.txt");
        let client_id = std::fs::read_to_string(&client_file)
            .map(|id| id.trim().to_owned())
            .ok()
            .filter(|id| auth::valid_client_id(id))
            .unwrap_or_default();
        Api {
            agent: ureq::Agent::config_builder()
                .timeout_global(Some(TIMEOUT))
                .http_status_as_error(false)
                // A redirect must not carry the token to another server.
                .max_redirects(0)
                .max_redirects_will_error(false)
                // Songs start sooner over a connection that is still open.
                .max_idle_age(KEEP_CONNECTION)
                .build()
                .into(),
            client_file,
            client_id: Mutex::new(client_id),
            tokens: Mutex::new(None),
            store: Store::new(folder.join("lists")),
            blocked: Mutex::new(read_times(&folder.join("limits.json"))),
            blocked_file: folder.join("limits.json"),
            played: Mutex::new(read_times(&folder.join("played.json"))),
            played_file: folder.join("played.json"),
            next_page: Mutex::new(Instant::now()),
            searches: Mutex::default(),
            hearts: Mutex::default(),
            here: Mutex::default(),
            edits: Mutex::default(),
            no_top_tracks: AtomicBool::new(false),
        }
    }

    pub fn client_id(&self) -> String {
        self.client_id.lock().unwrap().clone()
    }

    pub fn has_sign_in(&self) -> bool {
        !self.client_id().is_empty() && stored_refresh().is_some()
    }

    pub fn sign_in(&self, client_id: &str, cancelled: impl Fn() -> bool) -> Result<(), String> {
        let tokens = auth::sign_in(&self.agent, client_id, &cancelled).map_err(|e| match e {
            AuthError::Rejected(m) | AuthError::Other(m) => m,
        })?;
        let mut current = self.tokens.lock().unwrap();
        // Another attempt, or signing out, came first.
        if cancelled() {
            return Err("Sign-in was restarted".into());
        }
        store_refresh(&tokens.refresh)?;
        if let Some(folder) = self.client_file.parent() {
            let _ = std::fs::create_dir_all(folder);
        }
        std::fs::write(&self.client_file, client_id).map_err(|e| format!("Could not save: {e}"))?;
        let old = std::mem::replace(&mut *self.client_id.lock().unwrap(), client_id.to_owned());
        *current = Some(tokens);
        drop(current);
        if old != client_id {
            self.blocked.lock().unwrap().clear();
            let _ = std::fs::remove_file(&self.blocked_file);
        }
        // The lists of somebody else must not show up.
        let owner = self.store.owner();
        if owner.is_none() || self.me().ok() != owner {
            self.forget_lists()?;
        }
        Ok(())
    }

    fn forget_lists(&self) -> Result<(), String> {
        self.searches.lock().unwrap().clear();
        *self.hearts.lock().unwrap() = Hearts::default();
        *self.here.lock().unwrap() = None;
        self.played.lock().unwrap().clear();
        let _ = std::fs::remove_file(&self.played_file);
        self.store.forget()
    }

    /// Forgets the sign-in. Holding the lock lets a refresh that is under way
    /// finish first, so that it cannot bring the sign-in back.
    pub fn sign_out(&self) -> Result<(), String> {
        let mut tokens = self.tokens.lock().unwrap();
        *tokens = None;
        forget_refresh().and(self.forget_lists())
    }

    /// Holding the lock while refreshing keeps parallel calls from doing it twice.
    fn access_token(&self, rejected: Option<&str>) -> Result<String, ApiError> {
        let mut tokens = self.tokens.lock().unwrap();
        if let Some(t) = tokens.as_ref() {
            let fresh = t.expires_at > Instant::now() + Duration::from_secs(60);
            if fresh && rejected != Some(t.access.as_str()) {
                return Ok(t.access.clone());
            }
        }
        let old = tokens.as_ref().map(|t| t.refresh.clone()).or_else(stored_refresh).ok_or(ApiError::SignedOut)?;
        match auth::refresh(&self.agent, &self.client_id(), &old) {
            Ok(new) => {
                // Still usable from memory if saving fails; the next refresh
                // tries to save again.
                let _ = store_refresh(&new.refresh);
                let access = new.access.clone();
                *tokens = Some(new);
                Ok(access)
            }
            Err(AuthError::Rejected(_)) => {
                *tokens = None;
                let _ = forget_refresh();
                Err(ApiError::SignedOut)
            }
            Err(AuthError::Other(message)) => Err(ApiError::Other(message)),
        }
    }

    fn call(&self, url: &str, query: &[(&str, &str)], body: Option<&Value>) -> Result<Value, ApiError> {
        self.send(if body.is_some() { Method::Put } else { Method::Get }, url, query, body)
    }

    fn send(&self, method: Method, url: &str, query: &[(&str, &str)], body: Option<&Value>) -> Result<Value, ApiError> {
        // The token must never go to another server, whatever a reply links to.
        if !url.starts_with(API) {
            return Err(ApiError::Other("Spotify sent an unexpected link".into()));
        }
        let kind = kind(method, url);
        if let Some(seconds) = self.blocked_for(&kind) {
            return Err(ApiError::Busy(seconds));
        }
        let mut rejected: Option<String> = None;
        let mut waits = 0;
        loop {
            let token = self.access_token(rejected.as_deref())?;
            let bearer = format!("Bearer {token}");
            let query = query.iter().copied();
            let result = match method {
                Method::Get => self.agent.get(url).query_pairs(query).header("Authorization", &bearer).call(),
                Method::Delete => {
                    let request = self.agent.delete(url).query_pairs(query).header("Authorization", &bearer);
                    match body {
                        Some(body) => {
                            let request = request.header("Content-Type", "application/json");
                            request.force_send_body().send(body.to_string())
                        }
                        None => request.call(),
                    }
                }
                Method::Put | Method::Post => {
                    let request = if method == Method::Put { self.agent.put(url) } else { self.agent.post(url) };
                    request
                        .query_pairs(query)
                        .header("Authorization", &bearer)
                        .header("Content-Type", "application/json")
                        .send(body.map(Value::to_string).unwrap_or_default())
                }
            };
            let mut response = result.map_err(|e| ApiError::Other(format!("Could not reach Spotify: {e}")))?;
            let status = response.status().as_u16();
            match status {
                200..=299 => {
                    let text = response.body_mut().read_to_string().unwrap_or_default();
                    return Ok(serde_json::from_str(&text).unwrap_or_default());
                }
                401 if rejected.is_none() => rejected = Some(token),
                401 => return Err(ApiError::SignedOut),
                404 => return Err(ApiError::NotFound),
                429 => {
                    let wait = response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
                        .unwrap_or(2);
                    if wait > LONGEST_WAIT || waits == 2 {
                        self.block(kind, wait);
                        return Err(ApiError::Busy(wait));
                    }
                    waits += 1;
                    std::thread::sleep(Duration::from_secs(wait + 1));
                }
                _ => {
                    let text = response.body_mut().read_to_string().unwrap_or_default();
                    let reply: Value = serde_json::from_str(&text).unwrap_or_default();
                    let reason = reply["error"]["message"].as_str().unwrap_or("no reason given");
                    let message = format!("Spotify said no ({status}): {reason}");
                    return Err(match status {
                        403 if reason.to_lowercase().contains("scope") => ApiError::NotPermitted,
                        403 => ApiError::Forbidden(message),
                        _ => ApiError::Other(message),
                    });
                }
            }
        }
    }

    fn blocked_for(&self, kind: &str) -> Option<u64> {
        let until = *self.blocked.lock().unwrap().get(kind)?;
        until.checked_sub(now_ms() / 1000).filter(|left| (1..=LONGEST_BLOCK).contains(left))
    }

    fn block(&self, kind: String, seconds: u64) {
        let mut blocked = self.blocked.lock().unwrap();
        let now = now_ms() / 1000;
        blocked.retain(|_, until| *until > now);
        blocked.insert(kind, now + seconds);
        let _ = std::fs::write(&self.blocked_file, json!(*blocked).to_string());
    }

    /// Waits for the turn of one more page of a long list.
    fn take_turn(&self) {
        let turn = {
            let mut next = self.next_page.lock().unwrap();
            let turn = (*next).max(Instant::now());
            *next = turn + PAGE_PAUSE;
            turn
        };
        std::thread::sleep(turn.saturating_duration_since(Instant::now()));
    }

    /// Who is signed in.
    fn me(&self) -> Result<String, ApiError> {
        let age = self.store.age();
        let me = text(&self.call(&format!("{API}me"), &[], None)?["id"]);
        self.store.set_owner(age, &me);
        Ok(me)
    }

    /// Hands over the saved playlists, then Spotify's if they are different.
    pub fn playlists(&self, mut show: impl FnMut(Vec<Playlist>)) -> Result<(), ApiError> {
        const NAME: &str = "playlists";
        let unpack = |rows: &[Item]| {
            let playlist = |row: &Item| if let Item::Playlist(p) = row { Some(p.clone()) } else { None };
            rows.iter().filter_map(playlist).collect::<Vec<_>>()
        };
        let age = self.store.age();
        let old = self.store.read(NAME);
        if let Some(old) = &old {
            show(unpack(&old.rows));
            if self.is_fresh(NAME, LIST_FRESH) {
                return Ok(());
            }
        }
        let load = || {
            // Without an answer only shared playlists can be added to.
            let me = self.store.owner().or_else(|| self.me().ok()).unwrap_or_default();
            let mut rows = Vec::new();
            let mut page = self.call(&format!("{API}me/playlists"), &[("limit", "50")], None)?;
            loop {
                rows.extend(parse_playlists(&page, &me).into_iter().map(Item::Playlist));
                let Some(next) = page["next"].as_str().map(str::to_owned) else { return Ok(rows) };
                page = self.call(&next, &[], None)?;
            }
        };
        match load() {
            Ok(rows) if old.as_ref().is_some_and(|old| old.rows == rows) => self.store.touch(NAME),
            Ok(rows) => {
                show(unpack(&rows));
                self.store.write(NAME, age, &Saved { rows, ..Saved::default() });
            }
            Err(ApiError::Busy(_)) if old.is_some() => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }

    /// The user's playlists, albums and artists, sorted like Spotify does it:
    /// what was played last comes first. Hands over what is saved, then what
    /// Spotify says. False if this sign-in is too old for Spotify to tell all.
    pub fn library(&self, mut show: impl FnMut(Vec<Item>)) -> Result<bool, ApiError> {
        let saved = |name: &str| self.store.read(name).map(|list| list.rows).unwrap_or_default();
        let mut parts = ["playlists", "albums", FOLLOWED].map(saved);
        let mut shown = Vec::new();
        let mut update = |parts: &[Vec<Item>; 3]| {
            let rows = self.sort_by_use(parts.concat());
            if rows != shown {
                shown.clone_from(&rows);
                show(rows);
            }
        };
        update(&parts);
        let mut permitted = true;
        let mut allowed = |result: Result<(), ApiError>| {
            permitted &= !matches!(result, Err(ApiError::NotPermitted));
            result.is_ok()
        };
        if allowed(self.look_up_played()) {
            update(&parts);
        }
        self.playlists(|rows| parts[0] = rows.into_iter().map(Item::Playlist).collect())?;
        update(&parts);
        // Without an answer about the others the saved ones stay.
        let mut albums = Vec::new();
        let add = |_, rows| {
            albums.extend(rows);
            true
        };
        if self.albums(add).is_ok() {
            parts[1] = albums;
        }
        let mut artists = Vec::new();
        let add = |_, rows| {
            artists.extend(rows);
            true
        };
        if allowed(self.followed(add)) {
            parts[2] = artists;
        }
        update(&parts);
        Ok(permitted)
    }

    /// What was played last comes first, everything else stays in its order.
    pub fn sort_by_use(&self, mut rows: Vec<Item>) -> Vec<Item> {
        let played = self.played.lock().unwrap();
        rows.sort_by_cached_key(|row| std::cmp::Reverse(played.get(&row.uri()).copied().unwrap_or(0)));
        rows
    }

    /// Remembers that a playlist, an album or an artist was started.
    pub fn note_played(&self, uri: &str) {
        self.add_played([(uri.to_owned(), now_ms() / 1000)]);
    }

    fn add_played(&self, new: impl IntoIterator<Item = (String, u64)>) {
        let mut played = self.played.lock().unwrap();
        let before = played.clone();
        for (uri, at) in new {
            let last = played.entry(uri).or_default();
            *last = at.max(*last);
        }
        while played.len() > PLAYED {
            let oldest = played.iter().min_by_key(|(_, at)| **at).map(|(uri, _)| uri.clone());
            oldest.map(|uri| played.remove(&uri));
        }
        if *played != before {
            let _ = std::fs::write(&self.played_file, json!(*played).to_string());
        }
    }

    /// Asks Spotify what was played last, on any device.
    fn look_up_played(&self) -> Result<(), ApiError> {
        let reply = self.call(&format!("{API}me/player/recently-played"), &[("limit", "50")], None)?;
        self.add_played(list(&reply["items"]).filter_map(|item| {
            Some((item["context"]["uri"].as_str()?.to_owned(), unix_seconds(item["played_at"].as_str()?)?))
        }));
        Ok(())
    }

    /// The artists the user follows.
    fn followed(&self, show: impl FnMut(Option<Header>, Vec<Item>) -> bool) -> Result<(), ApiError> {
        let fresh = |name: &str| self.is_fresh(name, LIKED_FRESH);
        self.page(FOLLOWED.to_owned(), fresh, show, |on_page| {
            let limit = LIST_PAGE.to_string();
            let mut page = self.call(&format!("{API}me/following"), &[("type", "artist"), ("limit", &limit)], None)?;
            loop {
                let artists = &page["artists"];
                let wanted = on_page(None, list(&artists["items"]).filter_map(parse_artist).collect());
                let Some(next) = artists["next"].as_str().map(str::to_owned).filter(|_| wanted) else { return Ok(()) };
                page = self.call(&next, &[], None)?;
            }
        })
    }

    fn is_fresh(&self, name: &str, limit: Duration) -> bool {
        self.store.checked(name).is_some_and(|age| age < limit)
    }

    /// Loads a playlist, or the liked songs for `None`: first what is saved,
    /// then what Spotify has to add. `show` gets songs, and whether they replace
    /// all earlier ones. It returns false to stop early.
    pub fn tracks(
        &self,
        playlist: Option<&str>,
        mut show: impl FnMut(Vec<Item>, bool) -> bool,
    ) -> Result<(), ApiError> {
        let (url, name) = match playlist {
            Some(id) => (format!("{API}playlists/{}/items", checked(id)?), format!("playlist-{id}")),
            None => (format!("{API}me/tracks"), "liked".to_owned()),
        };
        let age = self.store.age();
        let old = self.store.read(&name);
        if let Some(old) = &old {
            if playlist.is_none() {
                self.know_liked(old);
            }
            if !show(old.rows.clone(), true) || (old.complete() && self.is_fresh(&name, LIST_FRESH)) {
                return Ok(());
            }
        }
        let edits = *self.edits.lock().unwrap();
        let mut new = Saved::default();
        let mut result = self.update(playlist, &url, old.as_ref(), &mut new, &mut show);
        for _ in 0..RESTARTS {
            if !matches!(result, Err(ApiError::Changed)) {
                break;
            }
            let mut so_far = old.clone().unwrap_or(std::mem::take(&mut new));
            if playlist.is_some() {
                // Nothing of it can be trusted.
                so_far.version.clear();
            }
            new = Saved::default();
            result = self.update(playlist, &url, Some(&so_far), &mut new, &mut show);
        }
        let changes = self.edits.lock().unwrap();
        let better = match &old {
            Some(old) if new.rows == old.rows && new.total == old.total && new.version == old.version => {
                if result.is_ok() && new.complete() {
                    self.store.touch(&name);
                }
                false
            }
            // Part of a list is worth keeping: next time the rest will do.
            Some(old) => new.complete() || (!old.complete() && new.seen > old.seen),
            None => true,
        };
        if better && (new.total > 0 || result.is_ok()) {
            self.store.write(&name, age, &new);
            if playlist.is_none() && self.store.age() == age {
                self.know_liked(&new);
            }
        }
        if *changes != edits {
            // This may or may not contain what the user just added or removed.
            self.store.doubt(&name);
        }
        drop(changes);
        match result {
            // What is on screen is all there is for now.
            Err(ApiError::Busy(_)) if old.is_some_and(|old| old.complete()) => Ok(()),
            other => other,
        }
    }

    /// Fills `new` with what Spotify has, using as much as possible of `old`,
    /// which is on screen already.
    fn update(
        &self,
        playlist: Option<&str>,
        url: &str,
        old: Option<&Saved>,
        new: &mut Saved,
        show: &mut impl FnMut(Vec<Item>, bool) -> bool,
    ) -> Result<(), ApiError> {
        let not_listed = |e| match e {
            ApiError::Forbidden(_) | ApiError::NotFound if playlist.is_some() => ApiError::NotListed,
            other => other,
        };
        if let Some(id) = playlist {
            let about = self.call(&format!("{API}playlists/{id}"), &[("fields", "snapshot_id")], None);
            new.version = text(&about.map_err(not_listed)?["snapshot_id"]);
            if let Some(old) = old.filter(|old| !new.version.is_empty() && old.version == new.version) {
                *new = old.clone();
            }
        }
        // Liked songs only come and go, but the songs of a playlist can move.
        let mut to_join = old.filter(|_| playlist.is_none());
        // While the old list is on screen, it stays until the new one is ready.
        let mut hidden = old.is_some() && new.seen == 0;
        let load = |start: usize| {
            let query = [("limit", &*LIST_PAGE.to_string()), ("offset", &*start.to_string())];
            let reply = self.call(url, &query, None)?;
            let items = reply["items"].as_array().map(Vec::as_slice).unwrap_or_default();
            let songs: Vec<_> = parse_items(items, start).into_iter().map(Item::Song).collect();
            Ok((songs, reply["total"].as_u64().unwrap_or(0) as usize))
        };
        let mut add = |new: &mut Saved, page: Vec<Item>| {
            new.seen = (new.seen + LIST_PAGE).min(new.total);
            new.rows.extend(page.iter().cloned());
            let joined = to_join.take_if(|old| join(new, old)).is_some();
            let wanted = if joined || (hidden && new.complete()) {
                hidden = false;
                old.is_some_and(|old| old.rows == new.rows) || show(new.rows.clone(), true)
            } else {
                hidden || show(page, false)
            };
            match (wanted, joined) {
                (false, _) => Next::Nothing,
                (_, true) => Next::Rest,
                _ => Next::Page,
            }
        };
        if new.seen == 0 {
            let (page, total) = load(0).map_err(not_listed)?;
            new.total = total;
            if add(new, page) == Next::Nothing {
                return Ok(());
            }
        }
        while !new.complete() {
            let start = new.seen;
            let total = new.total;
            let more = |page: usize| {
                self.take_turn();
                // Another total means that the places have shifted.
                match load(start + page * LIST_PAGE)? {
                    (songs, now) if now == total => Ok(songs),
                    _ => Err(ApiError::Changed),
                }
            };
            let mut next = Next::Page;
            in_order(0..(new.total - start).div_ceil(LIST_PAGE), more, |page| {
                next = add(new, page);
                next == Next::Page
            })?;
            if next == Next::Nothing {
                break;
            }
        }
        Ok(())
    }

    /// Finds songs, artists, albums and playlists with one request. More of one
    /// kind come only when the user asks for that kind.
    pub fn search(&self, text: &str, kind: Kind, mut on_page: impl FnMut(Vec<Item>) -> bool) -> Result<(), ApiError> {
        let age = self.store.age();
        let me = self.store.owner().unwrap_or_default();
        let ask = |kinds: &str, offset: usize| {
            let (limit, offset) = (SEARCH_PAGE.to_string(), offset.to_string());
            let query = [("q", text), ("type", kinds), ("limit", &limit), ("offset", &offset)];
            self.call(&format!("{API}search"), &query, None)
        };
        let known = self.searches.lock().unwrap().iter().find(|f| f.text == text).cloned();
        let found = match known {
            Some(found) => found,
            None => {
                let found = Found::new(text, &ask(&KINDS.map(|(_, name)| name).join(","), 0)?, &me);
                let mut searches = self.searches.lock().unwrap();
                if self.store.age() == age {
                    searches.truncate(SEARCHES - 1);
                    searches.insert(0, found.clone());
                }
                found
            }
        };
        let Some(part) = KINDS.iter().position(|(k, _)| *k == kind) else {
            on_page(found.all);
            return Ok(());
        };
        let (mut rows, mut complete) = found.parts[part].clone();
        if !on_page(rows.clone()) || complete {
            return Ok(());
        }
        for page in 1..SEARCH_PAGES {
            let reply = ask(KINDS[part].1, page * SEARCH_PAGE)?;
            let (more, last) = results(&reply, part, page * SEARCH_PAGE, &me);
            // Results move a little between two pages.
            let more: Vec<_> = more.into_iter().filter(|m| rows.iter().all(|r| r.address() != m.address())).collect();
            rows.extend(more.iter().cloned());
            complete = last || page + 1 == SEARCH_PAGES;
            if !on_page(more) {
                return Ok(());
            }
            if complete {
                break;
            }
        }
        if let Some(found) = self.searches.lock().unwrap().iter_mut().find(|f| f.text == text) {
            found.parts[part] = (rows, complete);
        }
        Ok(())
    }

    /// The songs that were found together with this one, from it on.
    pub fn found_with(&self, uri: &str) -> Vec<String> {
        let searches = self.searches.lock().unwrap();
        let mut lists = searches.iter().map(|f| f.parts[0].0.iter().map(Item::address).skip_while(|a| *a != uri));
        let songs: Vec<_> = lists
            .find_map(|l| Some(l.map(str::to_owned).collect::<Vec<_>>()).filter(|l| !l.is_empty()))
            .unwrap_or_default();
        if songs.is_empty() {
            vec![uri.to_owned()]
        } else {
            songs
        }
    }

    /// The results the user opened, the latest first.
    pub fn recent(&self) -> Vec<Item> {
        self.store.read(RECENT_NAME).map(|list| list.rows).unwrap_or_default()
    }

    /// Remembers that a result was opened.
    pub fn remember(&self, address: &str) {
        let age = self.store.age();
        let mut rows = self.recent();
        let is_it = |row: &&Item| !address.is_empty() && row.address() == address;
        let found = {
            let searches = self.searches.lock().unwrap();
            let mut all = searches.iter().flat_map(|f| f.parts.iter().flat_map(|(rows, _)| rows));
            all.find(is_it).or_else(|| rows.iter().find(is_it)).cloned()
        };
        let Some(found) = found else { return };
        rows.retain(|row| row.address() != address);
        rows.insert(0, found);
        rows.truncate(RECENT);
        self.store.write(RECENT_NAME, age, &Saved { rows, ..Saved::default() });
    }

    pub fn forget_recent(&self) {
        self.store.write(RECENT_NAME, self.store.age(), &Saved::default());
    }

    /// Loads the page of an album or artist, or hands over the saved one if it
    /// is not too old. The header comes with the first rows.
    fn page(
        &self,
        name: String,
        fresh: impl Fn(&str) -> bool,
        mut show: impl FnMut(Option<Header>, Vec<Item>) -> bool,
        load: impl FnOnce(&mut dyn FnMut(Option<Header>, Vec<Item>) -> bool) -> Result<(), ApiError>,
    ) -> Result<(), ApiError> {
        let age = self.store.age();
        if fresh(&name) {
            if let Some(old) = self.store.read(&name) {
                show(Some(old.header), old.rows);
                return Ok(());
            }
        }
        let mut new = Saved::default();
        let mut wanted = true;
        let result = load(&mut |header, rows| {
            if let Some(header) = &header {
                new.header.clone_from(header);
            }
            new.rows.extend(rows.iter().cloned());
            wanted = show(header, rows);
            wanted
        });
        match result {
            // An old page is better than none.
            Err(ApiError::Busy(_)) if new.rows.is_empty() => {
                let Some(old) = self.store.read(&name) else { return result };
                show(Some(old.header), old.rows);
                return Ok(());
            }
            Ok(()) if wanted => self.store.write(&name, age, &new),
            _ => {}
        }
        result
    }

    /// Albums do not change, so a saved one will always do.
    pub fn album(&self, id: &str, show: impl FnMut(Option<Header>, Vec<Item>) -> bool) -> Result<(), ApiError> {
        let id = checked(id)?;
        self.page(format!("album-{id}"), |_| true, show, |on_page| self.load_album(id, on_page))
    }

    /// An artist: the best known songs, then albums, then singles.
    pub fn artist(&self, id: &str, show: impl FnMut(Option<Header>, Vec<Item>) -> bool) -> Result<(), ApiError> {
        let id = checked(id)?;
        let fresh = |name: &str| self.is_fresh(name, ARTIST_FRESH);
        self.page(format!("artist-{id}"), fresh, show, |on_page| self.load_artist(id, on_page))
    }

    fn load_album(&self, id: &str, on_page: &mut dyn FnMut(Option<Header>, Vec<Item>) -> bool) -> Result<(), ApiError> {
        let album = self.call(&format!("{API}albums/{id}"), &[], None)?;
        let cover = pick_image(&album["images"], SMALL_COVER);
        // The songs of an album come without it.
        let parse = |page: &Value, start: usize| -> Vec<Item> {
            let songs = list(&page["items"]).enumerate().filter_map(|(i, t)| parse_track(t, start + i));
            songs.map(|t| Item::Song(Track { cover_url: cover.clone(), ..t })).collect()
        };
        let header = Header {
            title: text(&album["name"]),
            cover_url: pick_image(&album["images"], LARGE_COVER),
            artists: parse_artists(&album),
            year: year(&album),
        };
        let mut wanted = on_page(Some(header), parse(&album["tracks"], 0));
        let total = album["tracks"]["total"].as_u64().unwrap_or(0) as usize;
        let mut seen = list(&album["tracks"]["items"]).count();
        while wanted && seen > 0 && seen < total {
            let query = [("limit", &*LIST_PAGE.to_string()), ("offset", &*seen.to_string())];
            let page = self.call(&format!("{API}albums/{id}/tracks"), &query, None)?;
            let count = list(&page["items"]).count();
            if count == 0 {
                break;
            }
            wanted = on_page(None, parse(&page, seen));
            seen += count;
        }
        Ok(())
    }

    fn load_artist(
        &self,
        id: &str,
        on_page: &mut dyn FnMut(Option<Header>, Vec<Item>) -> bool,
    ) -> Result<(), ApiError> {
        let artist = self.call(&format!("{API}artists/{id}"), &[], None)?;
        let name = text(&artist["name"]);
        let cover_url = pick_image(&artist["images"], LARGE_COVER);
        if !on_page(Some(Header { title: name.clone(), cover_url, ..Header::default() }), Vec::new()) {
            return Ok(());
        }
        let songs = self.popular(id, &name)?;
        if !songs.is_empty() {
            let rows = std::iter::once(Item::Heading("Popular songs".into())).chain(songs.into_iter().map(Item::Song));
            if !on_page(None, rows.collect()) {
                return Ok(());
            }
        }
        for (group, heading) in [("album", "Albums"), ("single", "Singles and EPs")] {
            for page in 0..RELEASE_PAGES {
                let reply = self.call(
                    &format!("{API}artists/{id}/albums"),
                    &[
                        ("include_groups", group),
                        ("limit", &RELEASE_PAGE.to_string()),
                        ("offset", &(page * RELEASE_PAGE).to_string()),
                    ],
                    None,
                )?;
                let count = list(&reply["items"]).count();
                let mut rows: Vec<_> =
                    list(&reply["items"]).filter_map(|a| parse_album(a, false)).map(Item::Album).collect();
                if page == 0 && !rows.is_empty() {
                    rows.insert(0, Item::Heading(heading.into()));
                }
                if !on_page(None, rows) {
                    return Ok(());
                }
                if count < RELEASE_PAGE {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Spotify does not give every app its own list of an artist's popular
    /// songs. A search finds much the same.
    fn popular(&self, id: &str, name: &str) -> Result<Vec<Track>, ApiError> {
        if !self.no_top_tracks.load(SeqCst) {
            match self.call(&format!("{API}artists/{id}/top-tracks"), &[], None) {
                Ok(reply) => return Ok(list(&reply["tracks"]).filter_map(|t| parse_track(t, 0)).collect()),
                Err(ApiError::Forbidden(_)) => self.no_top_tracks.store(true, SeqCst),
                Err(ApiError::NotFound) => {}
                Err(e) => return Err(e),
            }
        }
        let query = format!("artist:\"{}\"", name.replace('"', " "));
        let limit = SEARCH_PAGE.to_string();
        let reply = self.call(&format!("{API}search"), &[("q", &query), ("type", "track"), ("limit", &limit)], None)?;
        let songs = list(&reply["tracks"]["items"]).filter_map(|t| parse_track(t, 0));
        // Others may have the same name.
        Ok(songs.filter(|t| t.artists.iter().any(|a| a.id == id)).collect())
    }

    /// Looks up a song, for its album and artists.
    pub fn track(&self, uri: &str) -> Result<Track, ApiError> {
        let id = uri.strip_prefix("spotify:track:").filter(|id| plain(id)).ok_or(ApiError::NotFound)?;
        parse_track(&self.call(&format!("{API}tracks/{id}"), &[], None)?, 0).ok_or(ApiError::NotFound)
    }

    /// Keeps in memory which songs are liked, so that no heart has to wait.
    fn know_liked(&self, list: &Saved) {
        if list.complete() {
            let ids = list.rows.iter().filter_map(Item::song).map(|t| t.uri.trim_start_matches(SONG).into());
            self.hearts.lock().unwrap().saved = Some(ids.collect());
        }
    }

    /// Whether the user likes a song or an album, if Pebble knows it without
    /// asking, and whether that is recent enough to rely on.
    pub fn heart(&self, uri: &str) -> Option<(bool, bool)> {
        let hearts = self.hearts.lock().unwrap();
        if let Some((liked, at)) = hearts.answers.get(uri) {
            return Some((*liked, at.elapsed() < LIKED_FRESH));
        }
        let liked = hearts.saved.as_ref()?.contains(uri.strip_prefix(SONG)?);
        Some((liked, self.is_fresh("liked", LIKED_FRESH)))
    }

    /// Asks Spotify about all of these that Pebble is not sure of, in one request.
    pub fn ask_hearts(&self, uris: &[&str]) -> Result<(), ApiError> {
        let mut unsure: Vec<&str> = Vec::new();
        for uri in uris {
            if !unsure.contains(uri) && !matches!(self.heart(uri), Some((_, true))) {
                unsure.push(uri);
            }
        }
        unsure.truncate(HEARTS);
        if unsure.is_empty() {
            return Ok(());
        }
        let asked = Instant::now();
        let reply = self.call(&format!("{API}me/library/contains"), &[("uris", &unsure.join(","))], None)?;
        let answers = &mut self.hearts.lock().unwrap().answers;
        answers.retain(|_, (_, at)| at.elapsed() < LIKED_FRESH);
        for (uri, liked) in unsure.iter().zip(list(&reply)) {
            // The user may have changed it meanwhile.
            if answers.get(*uri).is_none_or(|(_, at)| *at < asked) {
                answers.insert(uri.to_string(), (*liked == true, Instant::now()));
            }
        }
        Ok(())
    }

    /// Whether a song or an album is in the user's library.
    pub fn is_liked(&self, uri: &str) -> Result<bool, ApiError> {
        self.ask_hearts(&[uri])?;
        self.heart(uri).map(|(liked, _)| liked).ok_or(ApiError::NotFound)
    }

    pub fn like(&self, uri: &str, like: bool) -> Result<(), ApiError> {
        let answer = |liked| {
            let mut hearts = self.hearts.lock().unwrap();
            hearts.answers.insert(uri.to_owned(), (liked, Instant::now()));
            if let (Some(saved), Some(id)) = (&mut hearts.saved, uri.strip_prefix(SONG)) {
                _ = if liked { saved.insert(id.into()) } else { saved.remove(id) };
            }
        };
        answer(like);
        let method = if like { Method::Put } else { Method::Delete };
        self.send(method, &format!("{API}me/library"), &[("uris", uri)], None).inspect_err(|_| answer(!like))?;
        answer(like);
        if uri.starts_with("spotify:album:") {
            self.store.doubt("albums");
            return Ok(());
        }
        self.edit("liked", |list| {
            if like {
                return false;
            }
            list.remove(uri)
        });
        Ok(())
    }

    /// Changes a saved list the way Pebble changed Spotify's. If that is not
    /// possible, Spotify is asked the next time.
    fn edit(&self, name: &str, change: impl FnOnce(&mut Saved) -> bool) {
        let mut edits = self.edits.lock().unwrap();
        *edits += 1;
        let age = self.store.age();
        let fresh = self.is_fresh(name, LIST_FRESH);
        if let Some(mut list) = self.store.read(name) {
            if change(&mut list) {
                self.store.write(name, age, &list);
                if fresh {
                    return;
                }
            }
        }
        self.store.doubt(name);
    }

    /// Adds a song to the end of a playlist.
    pub fn add_to_playlist(&self, playlist: &str, uri: &str) -> Result<(), ApiError> {
        let url = format!("{API}playlists/{}/items", checked(playlist)?);
        let reply = self.send(Method::Post, &url, &[], Some(&json!({"uris": [uri]})))?;
        let name = format!("playlist-{playlist}");
        let fresh = self.is_fresh(&name, LIST_FRESH);
        self.edit(&name, |list| {
            // Only the new song is missing then, unless somebody else changed
            // the playlist as well, or it was loaded again already.
            let version = text(&reply["snapshot_id"]);
            let known = fresh && list.version != version;
            if known {
                list.version = version;
                list.total += 1;
            }
            known
        });
        Ok(())
    }

    /// Makes a private playlist with this song in it.
    pub fn create_playlist(&self, name: &str, uri: &str) -> Result<(), ApiError> {
        let body = json!({"name": name, "public": false});
        let reply = self.send(Method::Post, &format!("{API}me/playlists"), &[], Some(&body))?;
        self.store.doubt("playlists");
        self.add_to_playlist(&text(&reply["id"]), uri)
    }

    /// Takes a song out of a playlist, every time it is in there.
    pub fn remove_from_playlist(&self, playlist: &str, uri: &str) -> Result<(), ApiError> {
        let url = format!("{API}playlists/{}/items", checked(playlist)?);
        let reply = self.send(Method::Delete, &url, &[], Some(&json!({"items": [{"uri": uri}]})))?;
        let name = format!("playlist-{playlist}");
        let fresh = self.is_fresh(&name, LIST_FRESH);
        self.edit(&name, |list| {
            // Otherwise somebody else may have changed it as well.
            if fresh {
                list.remove(uri);
                list.version = text(&reply["snapshot_id"]);
            }
            fresh
        });
        Ok(())
    }

    /// The albums the user saved, the latest first.
    pub fn albums(&self, show: impl FnMut(Option<Header>, Vec<Item>) -> bool) -> Result<(), ApiError> {
        let fresh = |name: &str| self.is_fresh(name, LIST_FRESH);
        self.page("albums".to_owned(), fresh, show, |on_page| {
            let mut page = self.call(&format!("{API}me/albums"), &[("limit", &LIST_PAGE.to_string())], None)?;
            loop {
                let albums = list(&page["items"]).filter_map(|saved| parse_album(&saved["album"], true));
                let wanted = on_page(None, albums.map(Item::Album).collect());
                let Some(next) = page["next"].as_str().map(str::to_owned).filter(|_| wanted) else { return Ok(()) };
                page = self.call(&next, &[], None)?;
            }
        })
    }

    /// What plays next on the device that plays. Spotify does not say which of
    /// it the user put there.
    pub fn queue(&self) -> Result<Vec<Upcoming>, ApiError> {
        let reply = self.call(&format!("{API}me/player/queue"), &[], None)?;
        let songs = list(&reply["queue"]).filter_map(|t| parse_track(t, 0)).take(QUEUE_LIMIT).enumerate();
        Ok(songs.map(|(position, track)| Upcoming { track: Track { position, ..track }, queued: false }).collect())
    }

    /// The devices Spotify can play on right now.
    pub fn devices(&self) -> Result<Vec<Device>, ApiError> {
        let reply = self.call(&format!("{API}me/player/devices"), &[], None)?;
        Ok(reply["devices"].as_array().into_iter().flatten().filter_map(parse_device).collect())
    }

    /// Looks for this computer's player.
    pub fn find_here(&self, name: &str) -> Result<Option<String>, ApiError> {
        let found = self.devices()?.into_iter().find(|d| d.name == name).map(|d| d.id);
        self.here.lock().unwrap().clone_from(&found);
        Ok(found)
    }

    /// Where this computer's player was the last time.
    pub fn here(&self) -> Option<String> {
        self.here.lock().unwrap().clone()
    }

    /// Moves the music to another device. What was paused stays paused.
    pub fn transfer(&self, device: &str, play: bool) -> Result<(), ApiError> {
        let body = json!({"device_ids": [device], "play": play});
        self.call(&format!("{API}me/player"), &[], Some(&body)).map(drop)
    }

    /// What plays, and on which device. `None` if nothing does.
    pub fn player(&self) -> Result<Option<(Device, State)>, ApiError> {
        Ok(parse_player(&self.call(&format!("{API}me/player"), &[], None)?))
    }

    pub fn control(&self, command: &Command, device: &str) -> Result<(), ApiError> {
        let (method, path, value) = match command {
            Command::Activate | Command::ListQueue => return Ok(()),
            Command::Enqueue(uri) => (Method::Post, "queue", Some(("uri", uri.clone()))),
            Command::Play => (Method::Put, "play", None),
            Command::Pause => (Method::Put, "pause", None),
            Command::Next => (Method::Post, "next", None),
            Command::Previous => (Method::Post, "previous", None),
            Command::Seek(ms) => (Method::Put, "seek", Some(("position_ms", ms.to_string()))),
            Command::Volume(volume) => (Method::Put, "volume", Some(("volume_percent", volume.to_string()))),
            Command::Shuffle(on) => (Method::Put, "shuffle", Some(("state", on.to_string()))),
            Command::Repeat(repeat) => {
                let name = match repeat {
                    Repeat::Off => "off",
                    Repeat::Context => "context",
                    Repeat::Track => "track",
                };
                (Method::Put, "repeat", Some(("state", name.to_owned())))
            }
        };
        let mut query = vec![("device_id", device)];
        query.extend(value.as_ref().map(|(name, value)| (*name, value.as_str())));
        self.send(method, &format!("{API}me/player/{path}"), &query, None).map(drop)
    }

    pub fn play(&self, device: &str, start: &Start) -> Result<(), ApiError> {
        self.call(&format!("{API}me/player/play"), &[("device_id", device)], Some(&play_body(start))).map(drop)
    }
}

/// The address of a song without its ID.
const SONG: &str = "spotify:track:";
/// The saved list of results that were opened.
const RECENT_NAME: &str = "recent";

impl Found {
    fn new(text: &str, reply: &Value, me: &str) -> Self {
        let parts = std::array::from_fn(|part| results(reply, part, 0, me));
        let mut all = Vec::new();
        if let Some(top) = best(text, reply, &parts) {
            all.push(Item::Heading("Top result".into()));
            all.push(top);
        }
        for (part, (rows, _)) in parts.iter().enumerate().filter(|(_, (rows, _))| !rows.is_empty()) {
            all.push(Item::Section(KINDS[part].0));
            all.extend(rows.iter().take(SEARCH_SHARES[part]).cloned());
        }
        Found { text: text.to_owned(), all, parts }
    }
}

/// The results of one of the KINDS, and whether there are no more.
fn results(reply: &Value, part: usize, offset: usize, me: &str) -> (Vec<Item>, bool) {
    let found = &reply[format!("{}s", KINDS[part].1)]["items"];
    let read = |(i, item): (usize, &Value)| match KINDS[part].0 {
        Kind::All | Kind::Songs => parse_track(item, offset + i).map(Item::Song),
        Kind::Artists => parse_artist(item),
        Kind::Albums => parse_album(item, true).map(Item::Album),
        Kind::Playlists => parse_playlist(item, me).map(Item::Playlist),
    };
    (list(found).enumerate().filter_map(read).collect(), list(found).count() < SEARCH_PAGE)
}

/// Letters and digits in lower case, in words.
fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
}

/// Everything that was typed is in this name. The last word may not be finished.
fn fits(typed: &[String], name: &str) -> bool {
    let name = words(name);
    let last = typed.len().wrapping_sub(1);
    let found = |(i, word): (usize, &String)| name.iter().any(|n| n == word || (i == last && n.starts_with(word)));
    !typed.is_empty() && typed.iter().enumerate().all(found)
}

/// The result that was most likely meant. Spotify sorts each kind by itself but
/// does not say which one is best.
fn best(text: &str, reply: &Value, [songs, artists, albums, playlists]: &[(Vec<Item>, bool); 4]) -> Option<Item> {
    let typed = words(text);
    let [song, artist, album, playlist] = [songs, artists, albums, playlists].map(|(rows, _)| rows.first());
    let by = |id: &str| songs.0.iter().filter_map(Item::song).filter(|t| t.artists.iter().any(|a| a.id == id)).count();
    let artist_fits = matches!(artist, Some(Item::Artist(a, _)) if fits(&typed, &a.name) && by(&a.id) >= FAMOUS);
    let song_fits = song.and_then(Item::song).is_some_and(|t| fits(&typed, &format!("{} {}", t.title, t.artist)));
    let album_fits = matches!(album, Some(Item::Album(a)) if fits(&typed, &format!("{} {}", a.name, a.details)));
    let playlist_fits = matches!(playlist, Some(Item::Playlist(p)) if fits(&typed, &p.name));
    let fitting = [(artist_fits, artist), (song_fits, song), (album_fits, album), (playlist_fits, playlist)];
    let first = fitting.into_iter().filter(|(fits, _)| *fits).find_map(|(_, item)| item);
    let top = first.or(song).or(artist).or(album).or(playlist)?;
    // The same picture again, but sharp at a larger size.
    let is_it = |found: &&Value| found["uri"].as_str().is_some_and(|uri| uri.ends_with(top.address()));
    let raw = KINDS.iter().find_map(|(_, name)| list(&reply[format!("{name}s")]["items"]).find(is_it));
    let images =
        raw.map_or(&Value::Null, |r| if r["album"].is_object() { &r["album"]["images"] } else { &r["images"] });
    Some(Item::Top(Box::new(top.clone()), pick_image(images, LARGE_COVER)))
}

/// What to do after a page of a long list.
#[derive(PartialEq)]
enum Next {
    Page,
    /// Go on after what was saved.
    Rest,
    Nothing,
}

/// Completes the liked songs loaded so far with saved ones, if they fit.
///
/// Liked songs are only added at the top or removed, so their places all shift
/// by the difference of the two totals once every change has been passed.
fn join(new: &mut Saved, old: &Saved) -> bool {
    let shift = new.total as i64 - old.total as i64;
    let place = |track: &Track| track.position as i64;
    let as_before = |track: &Track| {
        let same = old.rows.binary_search_by_key(&(place(track) - shift), |row| row.song().map_or(-1, place));
        same.is_ok_and(|i| old.rows[i].song().is_some_and(|t| t.uri == track.uri))
    };
    let last = new.rows.iter().rev().take(PROOF).filter_map(Item::song);
    if last.clone().count() < PROOF || !last.clone().all(as_before) {
        return false;
    }
    let rest = old.rows.iter().filter_map(Item::song).filter(|t| place(t) + shift >= new.seen as i64);
    new.rows.extend(rest.map(|t| Item::Song(Track { position: (place(t) + shift) as usize, ..t.clone() })));
    new.seen = new.seen.max((old.seen as i64 + shift).max(0) as usize).min(new.total);
    true
}

/// The kind of a request, without the IDs in it. Spotify counts requests by
/// kind but does not say which ones it counts together.
fn kind(method: Method, url: &str) -> String {
    let path = url.strip_prefix(API).unwrap_or(url).split('?').next().unwrap_or_default();
    let mut parts: Vec<_> = path.split('/').collect();
    if parts.len() > 1 && matches!(parts[0], "playlists" | "albums" | "artists" | "tracks" | "users") {
        parts.remove(1);
    }
    let method = match method {
        Method::Get => "GET",
        Method::Put => "PUT",
        Method::Post => "POST",
        Method::Delete => "DELETE",
    };
    format!("{method} {}", parts.join("/"))
}

fn read_times(file: &std::path::Path) -> BTreeMap<String, u64> {
    let saved = std::fs::read(file).ok().and_then(|text| serde_json::from_slice::<Value>(&text).ok());
    let entries = saved.as_ref().and_then(Value::as_object).into_iter().flatten();
    entries.filter_map(|(kind, until)| Some((kind.clone(), until.as_u64()?))).collect()
}

/// Loads several pages at once but hands them over in order. Stops at the first
/// error or when `on_page` returns false.
fn in_order<T: Send, E: Send>(
    pages: std::ops::Range<usize>,
    load: impl Fn(usize) -> Result<T, E> + Sync,
    mut on_page: impl FnMut(T) -> bool,
) -> Result<(), E> {
    let upcoming = AtomicUsize::new(pages.start);
    let stopped = AtomicBool::new(false);
    let (sender, loaded) = mpsc::channel();
    std::thread::scope(|scope| {
        for _ in 0..PARALLEL.min(pages.len()) {
            let (sender, load, upcoming, stopped, end) = (sender.clone(), &load, &upcoming, &stopped, pages.end);
            scope.spawn(move || {
                while !stopped.load(SeqCst) {
                    let page = upcoming.fetch_add(1, SeqCst);
                    if page >= end || sender.send((page, load(page))).is_err() {
                        break;
                    }
                }
            });
        }
        drop(sender);
        let mut early = BTreeMap::new();
        let mut due = pages.start;
        for (page, result) in loaded {
            early.insert(page, result);
            while let Some(result) = early.remove(&due) {
                due += 1;
                let result = result.map(&mut on_page);
                if !matches!(result, Ok(true)) {
                    stopped.store(true, SeqCst);
                    return result.map(drop);
                }
            }
        }
        Ok(())
    })
}

/// The seconds since 1970 of a time like 2026-12-31T23:59:59.123Z.
fn unix_seconds(time: &str) -> Option<u64> {
    let mut numbers = time.split(|c: char| !c.is_ascii_digit()).map(|n| n.parse::<i64>().ok());
    let [year, month, day, hour, minute, second] = std::array::from_fn(|_| numbers.next().flatten());
    let (year, month) = (year?, month?);
    // Years start in March here, so that a leap day is their last one.
    let year = if month < 3 { year - 1 } else { year };
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day? - 1;
    let days = 365 * year + year / 4 - year / 100 + year / 400 + day_of_year - 719_468;
    u64::try_from(days * 86_400 + hour? * 3600 + minute? * 60 + second?).ok()
}

fn play_body(start: &Start) -> Value {
    match start {
        Start::Context { uri, position: Some(position) } => {
            json!({"context_uri": uri, "offset": {"position": position}})
        }
        Start::Context { uri, position: None } => json!({"context_uri": uri}),
        Start::Tracks(uris) => json!({"uris": uris}),
    }
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn year(album: &Value) -> String {
    album["release_date"].as_str().unwrap_or_default().chars().take(4).collect()
}

fn parse_artists(of: &Value) -> Vec<Artist> {
    let artist = |a: &Value| Some(Artist::new(a["uri"].as_str().unwrap_or_default(), a["name"].as_str()?));
    list(&of["artists"]).filter_map(artist).collect()
}

fn parse_artist(artist: &Value) -> Option<Item> {
    let found = Artist::new(artist["uri"].as_str()?, artist["name"].as_str()?);
    (!found.id.is_empty()).then(|| Item::Artist(found, pick_image(&artist["images"], SMALL_COVER)))
}

fn parse_album(album: &Value, by: bool) -> Option<Album> {
    let id = album["id"].as_str().filter(|id| plain(id))?;
    let kind = match album["album_type"].as_str() {
        Some("single") => "Single",
        Some("compilation") => "Compilation",
        _ => "Album",
    };
    let more = if by { names(&parse_artists(album)) } else { year(album) };
    Some(Album {
        id: id.to_owned(),
        name: text(&album["name"]),
        cover_url: pick_image(&album["images"], SMALL_COVER),
        details: if more.is_empty() { kind.to_owned() } else { format!("{kind} \u{b7} {more}") },
    })
}

fn parse_playlists(page: &Value, me: &str) -> Vec<Playlist> {
    list(&page["items"]).filter_map(|p| parse_playlist(p, me)).collect()
}

fn parse_playlist(playlist: &Value, me: &str) -> Option<Playlist> {
    let id = playlist["id"].as_str().filter(|id| plain(id))?;
    Some(Playlist {
        id: id.to_owned(),
        name: text(&playlist["name"]),
        uri: text(&playlist["uri"]),
        cover_url: pick_image(&playlist["images"], SMALL_COVER),
        large_cover_url: pick_image(&playlist["images"], LARGE_COVER),
        editable: playlist["collaborative"] == true || (!me.is_empty() && playlist["owner"]["id"] == me),
        by: text(&playlist["owner"]["display_name"]),
    })
}

#[derive(Clone, Copy)]
pub enum Size {
    Middle,
    Large,
}

/// The address of the same cover in another size. Spotify's covers of albums
/// have the size in the middle of their address, all others stay as they are.
pub fn cover_of_size(url: &str, size: Size) -> String {
    const START: &str = "https://i.scdn.co/image/ab67616d0000";
    let code = match size {
        Size::Middle => "1e02",
        Size::Large => "b273",
    };
    match url.strip_prefix(START).and_then(|rest| rest.get(4..)) {
        Some(rest) => format!("{START}{code}{rest}"),
        None => url.to_owned(),
    }
}

/// The smallest picture that is wide enough, else the widest one. Pictures that
/// users uploaded come without a width.
fn pick_image(images: &Value, width: u64) -> String {
    let mut known: Vec<_> = images
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| Some((i["width"].as_u64().unwrap_or(u64::MAX), i["url"].as_str()?)))
        .filter(|(_, url)| url.starts_with("https://"))
        .collect();
    known.sort_by_key(|(w, _)| *w);
    known.iter().find(|(w, _)| *w >= width).or(known.last()).map(|(_, url)| url.to_string()).unwrap_or_default()
}

fn parse_items(items: &[Value], start: usize) -> Vec<Track> {
    items
        .iter()
        .enumerate()
        .filter_map(|(i, entry)| {
            // Playlists use "item"; liked songs use "track".
            let track = if entry["item"].is_object() { &entry["item"] } else { &entry["track"] };
            parse_track(track, start + i)
        })
        .collect()
}

/// Leaves out devices that Spotify does not let others control.
fn parse_device(device: &Value) -> Option<Device> {
    if device["is_restricted"] == true {
        return None;
    }
    let id = device["id"].as_str().filter(|id| !id.is_empty())?;
    Some(Device { id: id.to_owned(), name: device["name"].as_str().unwrap_or_default().to_owned() })
}

fn parse_player(player: &Value) -> Option<(Device, State)> {
    let device = parse_device(&player["device"])?;
    let item = &player["item"];
    let playing = player["is_playing"] == true;
    let mut state = State {
        connected: true,
        logged_in: true,
        active: true,
        // Podcasts and adverts have no more than this.
        title: item["name"].as_str().unwrap_or_default().to_owned(),
        duration_ms: item["duration_ms"].as_u64().unwrap_or(0),
        playing,
        position_ms: player["progress_ms"].as_u64().unwrap_or(0),
        position_at_ms: now_ms(),
        speed: if playing { 1.0 } else { 0.0 },
        volume: player["device"]["volume_percent"].as_u64().unwrap_or(100).min(100) as u8,
        shuffle: player["shuffle_state"] == true,
        repeat: match player["repeat_state"].as_str() {
            Some("context") => Repeat::Context,
            Some("track") => Repeat::Track,
            _ => Repeat::Off,
        },
        ..State::default()
    };
    if let Some(track) = parse_track(item, 0) {
        state.uri = track.uri;
        state.people = pack(&track.artists);
        state.artist = track.artist;
        state.cover_url = track.cover_url;
        state.large_cover_url = pick_image(&item["album"]["images"], HUGE_COVER);
    }
    Some((device, state))
}

fn parse_track(track: &Value, position: usize) -> Option<Track> {
    let uri = track["uri"].as_str().filter(|uri| uri.starts_with("spotify:track:"))?;
    let artists = parse_artists(track);
    Some(Track {
        title: track["name"].as_str().unwrap_or_default().to_owned(),
        artist: names(&artists),
        artists,
        album: text(&track["album"]["name"]),
        album_id: track["album"]["id"].as_str().filter(|id| plain(id)).unwrap_or_default().to_owned(),
        uri: uri.to_owned(),
        duration_ms: track["duration_ms"].as_u64().unwrap_or(0),
        position,
        cover_url: pick_image(&track["album"]["images"], SMALL_COVER),
    })
}

/// Tests must not touch the sign-in of whoever runs them.
const CREDENTIAL: &str = if cfg!(test) { "Pebble test" } else { "Pebble" };

/// The refresh token works like a password, so Windows Credential Manager keeps it.
fn credential() -> Option<keyring::Entry> {
    keyring::Entry::new(CREDENTIAL, "spotify-refresh-token").ok()
}

fn stored_refresh() -> Option<String> {
    String::from_utf8(credential()?.get_secret().ok()?).ok().filter(|t| !t.is_empty())
}

fn store_refresh(token: &str) -> Result<(), String> {
    credential()
        .ok_or("Windows Credential Manager is not available")?
        .set_secret(token.as_bytes())
        .map_err(|e| format!("Could not save the sign-in: {e}"))
}

fn forget_refresh() -> Result<(), String> {
    match credential().ok_or("Windows Credential Manager is not available")?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(format!("Could not delete the sign-in: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(name: &str) -> Value {
        json!({"name": name, "uri": format!("spotify:track:{name}"), "duration_ms": 1000,
               "artists": [{"name": "A"}, {"name": "B"}]})
    }

    #[test]
    fn reads_what_another_device_plays() {
        let mut reply = json!({
            "device": {"id": "tv", "name": "TV", "is_restricted": false, "volume_percent": 30},
            "item": {"uri": "spotify:track:1", "name": "Song", "duration_ms": 9000, "artists": [{"name": "A"}],
                "album": {"images": []}},
            "is_playing": true, "progress_ms": 4000, "shuffle_state": true, "repeat_state": "context"
        });
        let (device, state) = parse_player(&reply).unwrap();
        assert_eq!((device.id.as_str(), device.name.as_str()), ("tv", "TV"));
        assert!(state.playing && state.shuffle && state.repeat == Repeat::Context);
        assert_eq!((state.title.as_str(), state.artist.as_str(), state.volume), ("Song", "A", 30));
        reply["item"] = Value::Null;
        assert_eq!(parse_player(&reply).unwrap().1.title, "");
        reply["device"]["is_restricted"] = json!(true);
        assert!(parse_player(&reply).is_none() && parse_player(&Value::Null).is_none());
    }

    #[test]
    fn positions_count_entries_that_are_not_shown() {
        let items = [
            json!({"item": track("one")}),
            json!({"item": null}),
            json!({"item": {"name": "file", "uri": "spotify:local:x"}}),
            json!({"track": track("two")}),
        ];
        let tracks = parse_items(&items, 50);
        let found: Vec<_> = tracks.iter().map(|t| (t.title.as_str(), t.position)).collect();
        assert_eq!(found, [("one", 50), ("two", 53)]);
        assert_eq!(tracks[0].artist, "A, B");
    }

    /// Liked songs with these names, of which so many are loaded.
    fn saved(names: &[usize], seen: usize) -> Saved {
        let song = |(position, name): (usize, &usize)| {
            Item::Song(Track { uri: format!("spotify:track:{name}"), position, ..Track::default() })
        };
        let rows = names.iter().enumerate().take(seen).map(song).collect();
        Saved { total: names.len(), seen: seen.min(names.len()), rows, ..Saved::default() }
    }

    #[test]
    fn joins_new_liked_songs_with_saved_ones() {
        let before: Vec<usize> = (100..400).collect();
        let old = saved(&before, 300);
        let check = |now: &[usize], pages: usize| {
            // Not before every change has been passed.
            for page in 1..pages {
                assert!(!join(&mut saved(now, page * LIST_PAGE), &old), "{page} of {pages}");
            }
            let mut new = saved(now, pages * LIST_PAGE);
            assert!(join(&mut new, &old));
            assert_eq!(new, saved(now, now.len()));
        };
        check(&before, 1);
        let added = |names: &[usize]| [names, &before].concat();
        check(&added(&[1, 2, 3]), 1);
        check(&added(&(1..46).collect::<Vec<_>>()), 2);
        let without = |list: &[usize], names: &[usize]| -> Vec<usize> {
            list.iter().copied().filter(|n| !names.contains(n)).collect()
        };
        check(&without(&before, &[180]), 2);
        check(&without(&before, &[110, 290]), 4);
        // One came and one went, so the total is the same.
        check(&without(&added(&[1]), &[230]), 3);
        // Only the beginning was saved.
        let mut new = saved(&added(&[1, 2]), LIST_PAGE);
        assert!(join(&mut new, &saved(&before, 150)));
        assert_eq!(new, saved(&added(&[1, 2]), 152));
        assert!(!join(&mut saved(&[1, 2, 3], 3), &saved(&[1, 2, 3], 3)), "too few to be sure");
    }

    #[test]
    fn stops_asking_while_spotify_refuses() {
        let kinds = [("playlists/abc/items", "GET playlists/items"), ("me/tracks?offset=50", "GET me/tracks")];
        for (path, expected) in kinds {
            assert_eq!(kind(Method::Get, &format!("{API}{path}")), expected);
        }
        let folder = std::env::temp_dir().join(format!("pebble-limits-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        Api::new(folder.clone()).block("GET me/tracks".into(), 14_689);
        // Also after a restart, and without a sign-in: nothing is sent.
        let api = Api::new(folder.clone());
        let error = api.call(&format!("{API}me/tracks"), &[("limit", "50")], None).unwrap_err();
        assert_eq!(error.to_string(), "Spotify's limit for requests is reached. Try again in about 4 hours.");
        assert!(matches!(api.call(&format!("{API}me/player"), &[], None), Err(ApiError::SignedOut)));
        api.block("GET me/player".into(), 0);
        assert_eq!(api.blocked_for("GET me/player"), None);
        std::fs::remove_dir_all(folder).unwrap();
        let words = [(30, "a minute"), (91, "2 minutes"), (7200, "about 2 hours"), (200_000, "about 2 days")];
        assert!(words.iter().all(|(seconds, text)| about(*seconds) == *text));
    }

    #[test]
    fn pages_arrive_in_order() {
        let slow_first = |page: usize| {
            std::thread::sleep(Duration::from_millis(if page % 4 == 1 { 20 } else { 1 }));
            if page == 30 {
                Err("broken")
            } else {
                Ok(page)
            }
        };
        let mut seen = Vec::new();
        let result = in_order(1..20, slow_first, |page| {
            seen.push(page);
            true
        });
        assert_eq!(result, Ok(()));
        assert!(seen.iter().copied().eq(1..20));

        let mut count = 0;
        assert_eq!(
            in_order(1..99, slow_first, |_| {
                count += 1;
                true
            }),
            Err("broken")
        );
        assert_eq!(count, 29);
        count = 0;
        assert_eq!(
            in_order(1..99, slow_first, |_| {
                count += 1;
                count < 5
            }),
            Ok(())
        );
        assert_eq!(count, 5);
        assert_eq!(in_order(1..1, slow_first, |_| panic!("no pages")), Ok(()));
    }

    #[test]
    fn picks_the_smallest_sharp_picture() {
        let image = |width: Value, name: &str| json!({"width": width, "url": format!("https://i/{name}")});
        let album = json!([image(json!(640), "l"), image(json!(300), "m"), image(json!(64), "s")]);
        assert_eq!(pick_image(&album, 60), "https://i/s");
        assert_eq!(pick_image(&album, 200), "https://i/m");
        assert_eq!(pick_image(&album, 2000), "https://i/l");
        assert_eq!(pick_image(&json!([image(Value::Null, "own")]), 60), "https://i/own");
        assert_eq!(pick_image(&json!([{"width": 64, "url": "http://plain"}]), 60), "");
        assert_eq!(pick_image(&json!([]), 60), "");
        assert_eq!(pick_image(&Value::Null, 60), "");
    }

    #[test]
    fn drops_playlists_with_unusable_ids() {
        let page = json!({"items": [
            {"id": "abc123", "name": "Good", "uri": "spotify:playlist:abc123", "owner": {"id": "me"}},
            {"id": "def", "name": "Shared", "uri": "x", "owner": {"id": "you"}, "collaborative": true},
            {"id": "ghi", "name": "Theirs", "uri": "x", "owner": {"id": "you"}},
            {"id": "../me", "name": "Bad", "uri": "x"}, null
        ]});
        let editable = |me| parse_playlists(&page, me).into_iter().map(|p| (p.name, p.editable)).collect::<Vec<_>>();
        let expected = |mine| [("Good".into(), mine), ("Shared".into(), true), ("Theirs".into(), false)];
        assert_eq!(editable("me"), expected(true));
        assert_eq!(editable(""), expected(false));
    }

    fn found(songs: &[(&str, &str)], artists: &[&str], albums: &[(&str, &str)]) -> Value {
        let by = |name: &str| json!([{"name": name, "uri": format!("spotify:artist:{}", name.replace(' ', ""))}]);
        let song = |(title, artist): &(&str, &str)| {
            let uri = format!("spotify:track:{}", title.replace(' ', ""));
            json!({"name": title, "uri": uri, "artists": by(artist), "album": {"images": [
                {"width": 64, "url": "https://i/s"}, {"width": 300, "url": "https://i/m"}]}})
        };
        let album = |(name, artist): &(&str, &str)| {
            let id = name.replace(' ', "");
            json!({"id": id, "uri": format!("spotify:album:{id}"), "name": name, "artists": by(artist)})
        };
        json!({
            "tracks": {"items": songs.iter().map(song).collect::<Vec<_>>()},
            "artists": {"items": artists.iter().map(|a| by(a)[0].clone()).collect::<Vec<_>>()},
            "albums": {"items": albums.iter().map(album).collect::<Vec<_>>()},
            // Spotify leaves out playlists of its own this way.
            "playlists": {"items": [null, {"id": "p1", "uri": "spotify:playlist:p1", "name": "Rain mix"}]},
        })
    }

    #[test]
    fn the_best_result_is_what_was_most_likely_meant() {
        let top = |text: &str, reply: &Value| match Found::new(text, reply, "").all.into_iter().nth(1) {
            Some(Item::Top(item, cover)) => (item.address().to_owned(), cover),
            other => panic!("{other:?}"),
        };
        let band = [("Rain", "The Dots"), ("Snow", "The Dots"), ("Fog", "The Dots"), ("Dots", "Nobody")];
        let reply = found(&band, &["The Dots", "Dots"], &[("Rain", "The Dots")]);
        assert_eq!(top("the do", &reply).0, "TheDots", "an artist, also before the name is typed in full");
        assert_eq!(top("rain", &reply), ("spotify:track:Rain".into(), "https://i/m".into()));
        assert_eq!(top("Rain the DOTS", &reply).0, "spotify:track:Rain");
        assert_eq!(top("rain mix", &reply).0, "p1");
        let reply = found(&[("Come here", "The Dots")], &["Long Road"], &[("Long Road", "The Dots")]);
        assert_eq!(top("long road", &reply).0, "LongRoad", "an album: nobody knows the artist");
        assert_eq!(top("something else", &reply).0, "spotify:track:Comehere");
        assert!(Found::new("x", &json!({}), "").all.is_empty());
    }

    #[test]
    fn a_search_shows_some_of_every_kind_and_keeps_the_rest() {
        let names: Vec<String> = (0..SEARCH_PAGE).map(|i| format!("Song {i}")).collect();
        let songs: Vec<_> = names.iter().map(|n| (n.as_str(), "A")).collect();
        let found = Found::new("song", &found(&songs, &["A"], &[]), "");
        assert_eq!(
            found.parts.each_ref().map(|(rows, last)| (rows.len(), *last)),
            [(10, false), (1, true), (0, true), (1, true)]
        );
        let kinds: Vec<_> =
            found.all.iter().filter_map(|i| if let Item::Section(k) = i { Some(*k) } else { None }).collect();
        assert_eq!(kinds, [Kind::Songs, Kind::Artists, Kind::Playlists]);
        assert_eq!(found.all.iter().filter_map(Item::song).count(), SEARCH_SHARES[0]);
    }

    #[test]
    fn hearts_are_known_without_asking() {
        let folder = std::env::temp_dir().join(format!("pebble-hearts-{}", std::process::id()));
        let api = Api::new(folder.clone());
        assert_eq!(api.heart("spotify:track:1"), None);
        let list = saved(&[1, 2], 2);
        api.know_liked(&saved(&[1, 2, 3], 2));
        assert_eq!(api.heart("spotify:track:1"), None, "a part of the list proves nothing");
        api.know_liked(&list);
        assert_eq!(api.heart("spotify:track:1"), Some((true, false)), "nobody knows how old it is");
        api.store.write("liked", 0, &list);
        assert_eq!(
            (api.heart("spotify:track:2"), api.heart("spotify:track:9")),
            (Some((true, true)), Some((false, true)))
        );
        assert_eq!(api.heart("spotify:album:1"), None);
        assert_eq!(api.ask_hearts(&["spotify:track:1", "spotify:track:9"]).is_ok(), true, "nothing to ask");
        // Without a sign-in the change fails, and the heart is what it was.
        assert!(api.like("spotify:track:2", false).is_err());
        assert_eq!(api.heart("spotify:track:2"), Some((true, true)));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn remembers_what_was_opened() {
        let folder = std::env::temp_dir().join(format!("pebble-recent-{}", std::process::id()));
        let api = Api::new(folder.clone());
        let songs = [("One", "A"), ("Two", "A")];
        api.searches.lock().unwrap().push(Found::new("o", &found(&songs, &["A"], &[]), ""));
        for address in ["spotify:track:One", "A", "spotify:track:One", "unknown", ""] {
            api.remember(address);
        }
        let recent = || api.recent().iter().map(|i| i.address().to_owned()).collect::<Vec<_>>();
        assert_eq!(recent(), ["spotify:track:One", "A"]);
        api.searches.lock().unwrap().clear();
        api.remember("A");
        assert_eq!(recent(), ["A", "spotify:track:One"], "also from that list itself");
        api.forget_recent();
        assert!(recent().is_empty());
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn packs_artists_with_commas_in_their_names() {
        let artists =
            [Artist::new("spotify:artist:a1", "Tyler, The Creator"), Artist::new("spotify:artist:../me", "B\tC")];
        assert_eq!((artists[1].id.as_str(), artists[1].name.as_str()), ("", "B C"));
        assert_eq!(unpack(&pack(&artists)), artists);
        assert_eq!(names(&artists), "Tyler, The Creator, B C");
        assert!(unpack("").is_empty());
    }

    #[test]
    fn reads_albums() {
        let mut album = json!({"id": "a1", "name": "N", "album_type": "single", "release_date": "1998-03-10",
            "artists": [{"name": "A", "uri": "spotify:artist:x"}]});
        assert_eq!(parse_album(&album, false).unwrap().details, "Single \u{b7} 1998");
        assert_eq!(parse_album(&album, true).unwrap().details, "Single \u{b7} A");
        album["id"] = json!("../me");
        assert_eq!(parse_album(&album, true), None);
    }

    #[test]
    fn never_sends_the_token_to_other_servers() {
        let api = Api::new(std::env::temp_dir().join("pebble-no-such-folder"));
        for url in ["https://example.com/v1/", "http://api.spotify.com/v1/", "https://api.spotify.com.evil.test/v1/"] {
            assert!(matches!(api.call(url, &[], None), Err(ApiError::Other(m)) if m.contains("unexpected")));
        }
    }

    #[test]
    fn builds_play_requests() {
        let context = play_body(&Start::Context { uri: "spotify:playlist:x".into(), position: Some(7) });
        assert_eq!(context, json!({"context_uri": "spotify:playlist:x", "offset": {"position": 7}}));
        let unlisted = play_body(&Start::Context { uri: "spotify:playlist:x".into(), position: None });
        assert_eq!(unlisted, json!({"context_uri": "spotify:playlist:x"}));
        assert_eq!(play_body(&Start::Tracks(vec!["u".into()])), json!({"uris": ["u"]}));
    }

    #[test]
    fn signing_out_leaves_nothing_behind() {
        let api = Api::new(std::env::temp_dir().join("pebble-no-such-folder"));
        store_refresh("made up").unwrap();
        assert_eq!(stored_refresh().as_deref(), Some("made up"));
        assert_eq!(api.sign_out(), Ok(()));
        assert_eq!(stored_refresh(), None);
        assert_eq!(api.sign_out(), Ok(()), "signing out twice is fine");
        assert!(matches!(api.access_token(None), Err(ApiError::SignedOut)));
    }

    #[test]
    fn reads_times() {
        assert_eq!(unix_seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(unix_seconds("2000-02-29T12:00:01.5Z"), Some(951_825_601));
        assert_eq!(unix_seconds("2026-12-31T23:59:59.999Z"), Some(1_798_761_599));
        assert_eq!(unix_seconds("yesterday"), None);
        assert_eq!(unix_seconds("1960-01-01T00:00:00Z"), None);
    }

    #[test]
    fn the_library_starts_with_what_was_played_last() {
        let folder = std::env::temp_dir().join(format!("pebble-played-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let api = Api::new(folder.clone());
        let artist = |id: &str| Item::Artist(Artist { id: id.into(), name: id.into() }, String::new());
        let album = |id: &str| Item::Album(Album { id: id.into(), ..Album::default() });
        let rows = vec![artist("a"), artist("b"), album("c"), album("d")];
        assert_eq!(api.sort_by_use(rows.clone()), rows);
        api.add_played([("spotify:album:d".into(), 5), ("spotify:artist:b".into(), 9), ("spotify:album:d".into(), 3)]);
        assert_eq!(api.sort_by_use(rows.clone()), [artist("b"), album("d"), artist("a"), album("c")]);
        // It is still known at the next start.
        let again = Api::new(folder.clone());
        assert_eq!(again.sort_by_use(rows.clone())[0], artist("b"));
        again.note_played("spotify:album:c");
        assert_eq!(again.sort_by_use(rows)[0], album("c"));
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn finds_the_same_cover_in_other_sizes() {
        let small = "https://i.scdn.co/image/ab67616d00004851c0ffee";
        assert_eq!(cover_of_size(small, Size::Middle), "https://i.scdn.co/image/ab67616d00001e02c0ffee");
        assert_eq!(cover_of_size(small, Size::Large), "https://i.scdn.co/image/ab67616d0000b273c0ffee");
        for other in ["", "https://i.scdn.co/image/ab67616d0000", "https://mosaic.scdn.co/60/x", "file:C:/a.mp3"] {
            assert_eq!(cover_of_size(other, Size::Middle), other);
        }
    }
}
