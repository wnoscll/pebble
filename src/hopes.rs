//! What the user asked for and the player has not confirmed yet. The window
//! shows it at once, so that no button has to wait for Spotify.

use crate::api::{self, Track};
use crate::soloist::{Command, State};

/// Players send older news for a moment after a command, so what was asked for
/// is held at least this long. In milliseconds, like all times here.
const SETTLE: u64 = 600;
/// Without an answer by then, the window shows what the player says.
const LIMIT: u64 = 5000;
/// Starting a song can include waking the player up.
const START_LIMIT: u64 = 10_000;
/// Later than this, the window shows that it is waiting.
const PATIENCE: u64 = 350;
/// Players do not jump to a place quite exactly.
const NEAR: u64 = 1500;
/// When several songs are skipped, the player passes the ones between for so
/// long. If it stays at another song than expected, that one is right.
const PASSING: u64 = 1500;

#[derive(Clone, Debug, PartialEq)]
pub enum Hope {
    Do(Command),
    /// A song starts. Its address is empty when it is not known.
    Start(String),
}

impl Hope {
    /// Of the hopes about the same thing only the last one counts.
    fn about(&self) -> u8 {
        match self {
            Hope::Start(_) | Hope::Do(Command::Play | Command::Pause) => 0,
            Hope::Do(Command::Seek(_)) => 1,
            Hope::Do(Command::Volume(_)) => 2,
            Hope::Do(Command::Shuffle(_)) => 3,
            Hope::Do(Command::Repeat(_)) => 4,
            Hope::Do(Command::Next | Command::Previous) => 5,
            // These change nothing that the controls show.
            Hope::Do(Command::Activate | Command::Enqueue(_) | Command::ListQueue) => 6,
        }
    }

    fn limit(&self) -> u64 {
        match self {
            Hope::Start(_) => START_LIMIT,
            _ => LIMIT,
        }
    }

    /// Something the user waits to hear.
    fn is_heard(&self) -> bool {
        matches!(self, Hope::Start(_) | Hope::Do(Command::Play | Command::Next | Command::Previous))
    }
}

struct Entry {
    hope: Hope,
    since: u64,
    /// The song and the place in it at that time.
    uri: String,
    position: u64,
    /// The song that will most likely play then.
    song: Option<Track>,
    met: bool,
}

impl Entry {
    fn age(&self, now: u64) -> u64 {
        now.saturating_sub(self.since)
    }

    fn is_met(&self, state: &State, now: u64) -> bool {
        let same_song = state.uri == self.uri;
        if let Some(song) = &self.song {
            let playing = state.playing || !matches!(self.hope, Hope::Start(_));
            return self.met || playing && (state.uri == song.uri || (!same_song && self.age(now) > PASSING));
        }
        match &self.hope {
            // Spotify may play another copy of the song, with another address.
            Hope::Start(uri) => state.playing && (state.uri == *uri || !same_song),
            Hope::Do(Command::Play) => state.playing,
            Hope::Do(Command::Pause) => !state.playing,
            Hope::Do(Command::Seek(to)) => {
                let played = if state.playing { self.age(now) } else { 0 };
                !same_song || state.position_now(now).abs_diff(to + played) < NEAR
            }
            Hope::Do(Command::Volume(volume)) => state.volume == *volume,
            Hope::Do(Command::Shuffle(on)) => state.shuffle == *on,
            Hope::Do(Command::Repeat(repeat)) => state.repeat == *repeat,
            // Either another song, or the same one from its start.
            Hope::Do(Command::Next | Command::Previous) => {
                self.met || !same_song || state.position_now(now) < self.position
            }
            Hope::Do(Command::Activate | Command::Enqueue(_) | Command::ListQueue) => true,
        }
    }

    fn show(&self, state: &mut State, now: u64) {
        let same_song = state.uri == self.uri;
        if let Some(song) = self.song.as_ref().filter(|song| !self.met && state.uri != song.uri) {
            state.uri.clone_from(&song.uri);
            state.title.clone_from(&song.title);
            state.artist.clone_from(&song.artist);
            state.people = api::pack(&song.artists);
            state.cover_url = api::cover_of_size(&song.cover_url, api::Size::Middle);
            state.large_cover_url = api::cover_of_size(&song.cover_url, api::Size::Large);
            state.duration_ms = song.duration_ms;
            state.position_ms = 0;
            state.position_at_ms = now;
            state.speed = 0.0;
        }
        match self.hope {
            // The time stands still until the song is heard.
            Hope::Start(_) | Hope::Do(Command::Play) => state.playing = true,
            Hope::Do(Command::Pause) if state.playing => {
                state.position_ms = if same_song { self.position } else { state.position_now(now) };
                state.position_at_ms = now;
                state.speed = 0.0;
                state.playing = false;
            }
            Hope::Do(Command::Seek(to)) if same_song => {
                state.position_ms = to;
                state.position_at_ms = self.since;
            }
            Hope::Do(Command::Volume(volume)) => state.volume = volume,
            Hope::Do(Command::Shuffle(on)) => state.shuffle = on,
            Hope::Do(Command::Repeat(repeat)) => state.repeat = repeat,
            Hope::Do(_) => {}
        }
    }
}

/// `P` tells the players apart that the controls can belong to.
pub struct Hopes<P> {
    entries: Vec<Entry>,
    player: Option<P>,
    /// Counts the times the user asked for music or for silence.
    turn: u64,
    music: bool,
}

impl<P> Default for Hopes<P> {
    fn default() -> Self {
        Hopes { entries: Vec::new(), player: None, turn: 0, music: false }
    }
}

impl<P: PartialEq> Hopes<P> {
    /// `shown` is what the window shows now, and `song` what will play then, if
    /// that is known. Gives the number of the turn.
    pub fn add(&mut self, hope: Hope, song: Option<Track>, shown: &State, now: u64) -> u64 {
        if hope.about() == 0 {
            self.turn += 1;
            self.music = hope != Hope::Do(Command::Pause);
        }
        // The song that is shown may itself be hoped for: the player is still
        // where it was before that.
        let waits = |e: &&Entry| !e.met && e.song.as_ref().is_some_and(|song| song.uri == shown.uri);
        let from = self.entries.iter().find(waits).map(|e| (e.uri.clone(), e.position));
        let (uri, position) = from.unwrap_or_else(|| (shown.uri.clone(), shown.position_now(now)));
        let song = song.filter(|song| song.uri != uri && !song.title.is_empty());
        // Skipping and starting a song are both about which song plays.
        let same = |e: &Entry| e.hope.about() == hope.about() || (song.is_some() && e.song.is_some());
        self.entries.retain(|e| !same(e));
        self.entries.push(Entry { hope, since: now, uri, position, song, met: false });
        self.turn
    }

    /// The user asked for nothing else since this turn.
    pub fn is_current(&self, turn: u64) -> bool {
        self.turn == turn
    }

    pub fn wants_silence(&self) -> bool {
        !self.music
    }

    /// Gives up: the player cannot do it.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// The state of this player with everything in it that is still hoped for.
    pub fn show(&mut self, mut state: State, player: P, now: u64) -> State {
        if !state.connected {
            self.clear();
        }
        if self.player.as_ref().is_some_and(|before| *before != player) {
            // Another player has its own volume and place in the song.
            self.entries.retain(|e| e.hope.about() == 0);
        }
        self.player = Some(player);
        self.entries.retain_mut(|e| {
            e.met = e.is_met(&state, now);
            e.age(now) < if e.met { SETTLE } else { e.hope.limit() }
        });
        self.entries.iter().for_each(|e| e.show(&mut state, now));
        state
    }

    /// The user has waited for some time to hear something.
    pub fn is_waiting(&self, now: u64) -> bool {
        self.entries.iter().any(|e| !e.met && e.hope.is_heard() && e.age(now) >= PATIENCE)
    }

    /// The song that starts, if one does and it is known.
    pub fn starting(&self) -> &str {
        let mut waiting = self.entries.iter().filter(|e| !e.met);
        let uri = waiting.find_map(|e| if let Hope::Start(uri) = &e.hope { Some(uri) } else { None });
        uri.map_or("", String::as_str)
    }

    /// How long until this has something else to show, if nothing happens.
    pub fn next_change(&self, now: u64) -> Option<u64> {
        let times = self.entries.iter().flat_map(|e| {
            let passing = if e.song.is_some() { PASSING } else { SETTLE };
            [PATIENCE, SETTLE, passing, e.hope.limit()].map(|t| e.since + t)
        });
        times.filter(|t| *t > now).min().map(|t| t - now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::soloist::Repeat;

    fn playing(uri: &str, position: u64, now: u64) -> State {
        State {
            connected: true,
            playing: true,
            uri: uri.into(),
            duration_ms: 200_000,
            position_ms: position,
            position_at_ms: now,
            speed: 1.0,
            ..State::default()
        }
    }

    fn paused(uri: &str, position: u64) -> State {
        State { playing: false, speed: 0.0, ..playing(uri, position, 0) }
    }

    #[test]
    fn a_pause_shows_at_once_and_holds_against_old_news() {
        let mut hopes = Hopes::default();
        let state = playing("a", 10_000, 1000);
        hopes.add(Hope::Do(Command::Pause), None, &state, 3000);
        for now in [3000, 3300, 5000] {
            let shown = hopes.show(state.clone(), 0, now);
            assert!(!shown.playing, "at {now}");
            assert_eq!(shown.position_now(now + 400), 12_000, "the time stands still");
        }
        // The player gives in, and may then be started from elsewhere.
        assert!(!hopes.show(paused("a", 12_010), 0, 5100).playing);
        assert!(hopes.show(playing("a", 12_010, 5200), 0, 5200).playing);
    }

    #[test]
    fn without_an_answer_the_truth_comes_back() {
        let mut hopes = Hopes::default();
        hopes.add(Hope::Do(Command::Play), None, &paused("a", 500), 1000);
        let shown = hopes.show(paused("a", 500), 0, 1000);
        assert!(shown.playing && shown.position_now(3000) == 500);
        assert!(!hopes.is_waiting(1200) && hopes.is_waiting(1000 + PATIENCE));
        assert_eq!(hopes.next_change(1000), Some(PATIENCE));
        assert_eq!(hopes.next_change(1000 + SETTLE), Some(LIMIT - SETTLE));
        assert!(!hopes.show(paused("a", 500), 0, 1000 + LIMIT).playing);
        assert!(!hopes.is_waiting(1000 + LIMIT) && hopes.next_change(1000 + LIMIT).is_none());
    }

    #[test]
    fn quick_clicks_end_where_the_last_one_said() {
        let mut hopes = Hopes::default();
        let state = playing("a", 0, 0);
        let first = hopes.add(Hope::Do(Command::Pause), None, &state, 0);
        let second = hopes.add(Hope::Do(Command::Play), None, &state, 100);
        assert!(!hopes.is_current(first) && hopes.is_current(second) && !hopes.wants_silence());
        // The first click arrives late, when the second one seemed to be met.
        assert!(hopes.show(state.clone(), 0, 150).playing);
        assert!(hopes.show(paused("a", 100), 0, 300).playing);
        assert!(hopes.show(paused("a", 100), 0, 900).playing);
        assert!(hopes.show(playing("a", 100, 950), 0, 950).playing);
        // Settled, so this pause comes from another device.
        assert!(!hopes.show(paused("a", 100), 0, 1000).playing);
    }

    #[test]
    fn a_song_starts_until_it_or_another_copy_plays() {
        let mut hopes = Hopes::default();
        let old = playing("old", 0, 0);
        hopes.add(Hope::Start("new".into()), None, &old, 0);
        assert_eq!(hopes.show(old.clone(), 0, 200).uri, "old");
        assert_eq!(hopes.starting(), "new");
        assert!(!hopes.is_waiting(200) && hopes.is_waiting(400));
        hopes.show(playing("copy", 0, 500), 0, 500);
        assert!(hopes.starting().is_empty() && !hopes.is_waiting(500));

        // From silence the button changes at once.
        hopes.add(Hope::Start(String::new()), None, &paused("old", 0), 2000);
        assert!(hopes.show(paused("old", 0), 0, 2000).playing);
        hopes.clear();
        assert!(!hopes.show(paused("old", 0), 0, 2010).playing);
    }

    #[test]
    fn skipping_is_over_with_another_song_or_a_new_start() {
        for after in [playing("b", 0, 900), playing("a", 0, 900)] {
            let mut hopes = Hopes::default();
            let state = playing("a", 9000, 0);
            hopes.add(Hope::Do(Command::Next), None, &state, 0);
            hopes.show(state, 0, 500);
            assert!(hopes.is_waiting(500));
            hopes.show(after, 0, 900);
            assert!(!hopes.is_waiting(900));
        }
    }

    #[test]
    fn details_show_at_once_but_only_for_their_player() {
        let mut hopes = Hopes::default();
        let state = playing("a", 1000, 0);
        for command in
            [Command::Seek(90_000), Command::Volume(30), Command::Shuffle(true), Command::Repeat(Repeat::Track)]
        {
            hopes.add(Hope::Do(command), None, &state, 0);
        }
        let shown = hopes.show(state.clone(), 0, 200);
        assert_eq!((shown.position_now(200), shown.volume), (90_200, 30));
        assert!(shown.shuffle && shown.repeat == Repeat::Track);
        assert_eq!(hopes.show(playing("b", 0, 300), 0, 300).position_now(300), 0, "not in another song");
        let other = hopes.show(state, 1, 400);
        assert!(!other.shuffle && other.volume == 0 && other.position_now(400) == 1400);
    }

    #[test]
    fn a_lost_connection_ends_all_hopes() {
        let mut hopes = Hopes::default();
        hopes.add(Hope::Do(Command::Play), None, &paused("a", 0), 0);
        assert!(!hopes.show(State::default(), 0, 10).playing);
        assert_eq!(hopes.next_change(10), None);
    }

    fn track(uri: &str) -> Track {
        Track { uri: uri.into(), title: format!("Title of {uri}"), duration_ms: 90_000, ..Track::default() }
    }

    #[test]
    fn the_next_song_shows_before_the_player_gets_there() {
        let mut hopes = Hopes::default();
        let a = playing("a", 50_000, 0);
        hopes.add(Hope::Do(Command::Next), Some(track("b")), &a, 1000);
        let shown = hopes.show(a.clone(), (), 1100);
        assert_eq!((shown.uri.as_str(), shown.title.as_str(), shown.position_now(1200)), ("b", "Title of b", 0));
        assert!(shown.playing && shown.duration_ms == 90_000);
        // Skipped again before the player did anything: it passes b on its way.
        hopes.add(Hope::Do(Command::Next), Some(track("c")), &shown, 1200);
        assert_eq!(hopes.show(a, (), 1300).uri, "c");
        assert_eq!(hopes.show(playing("b", 0, 1400), (), 1400).uri, "c");
        let there = hopes.show(playing("c", 0, 1500), (), 2000);
        assert_eq!((there.uri.as_str(), there.position_now(2000)), ("c", 500));
    }

    #[test]
    fn the_player_is_right_about_the_next_song() {
        let mut hopes = Hopes::default();
        let a = playing("a", 50_000, 0);
        hopes.add(Hope::Do(Command::Next), Some(track("b")), &a, 1000);
        assert_eq!(hopes.show(playing("x", 0, 1200), (), 1200).uri, "b");
        assert_eq!(hopes.show(playing("x", 0, 1200), (), 2600).uri, "x");
        // It does not come back.
        assert_eq!(hopes.show(playing("x", 0, 1200), (), 2700).uri, "x");
        // Without an answer the old song comes back.
        hopes.add(Hope::Start("b".into()), Some(track("b")), &a, 10_000);
        assert_eq!(hopes.show(a.clone(), (), 19_000).uri, "b");
        assert_eq!(hopes.show(a, (), 20_100).uri, "a");
    }

    #[test]
    fn a_chosen_song_replaces_a_skipped_one() {
        let mut hopes = Hopes::default();
        let a = playing("a", 50_000, 0);
        hopes.add(Hope::Do(Command::Next), Some(track("b")), &a, 1000);
        let shown = hopes.show(a.clone(), (), 1050);
        hopes.add(Hope::Start("z".into()), Some(track("z")), &shown, 1100);
        assert_eq!(hopes.show(a, (), 1200).uri, "z");
        assert_eq!(hopes.starting(), "z");
    }
}
