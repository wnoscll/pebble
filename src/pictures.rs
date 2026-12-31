//! Draws the window into pictures without opening one, with made-up songs:
//! cargo test pictures -- --ignored
//! They end up in the folder PEBBLE_PICTURES, or in `pebble-pictures` among the
//! temporary files.

use super::*;
use api::Album;
use lyrics::Line;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use slint::Rgb8Pixel;

struct Paper;

thread_local! {
    static CLOCK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

impl Platform for Paper {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
    }

    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(CLOCK.get())
    }
}

/// A cover in two colors that no artist has to be asked about.
fn cover(number: usize, side: u32) -> slint::SharedPixelBuffer<Rgb8Pixel> {
    const COLORS: [[[f32; 3]; 2]; 6] = [
        [[28.0, 92.0, 104.0], [240.0, 170.0, 90.0]],
        [[120.0, 40.0, 90.0], [250.0, 190.0, 150.0]],
        [[30.0, 40.0, 100.0], [120.0, 200.0, 230.0]],
        [[60.0, 90.0, 40.0], [230.0, 220.0, 130.0]],
        [[150.0, 60.0, 40.0], [250.0, 210.0, 170.0]],
        [[50.0, 40.0, 60.0], [190.0, 150.0, 220.0]],
    ];
    let [dark, bright] = COLORS[number % COLORS.len()];
    let mut picture = slint::SharedPixelBuffer::new(side, side);
    for (i, pixel) in picture.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = ((i as u32 % side) as f32 / side as f32, (i as u32 / side) as f32 / side as f32);
        let sun = (x - 0.6).hypot(y - 0.45) < 0.22;
        let part = if sun { 1.0 } else { (y * 0.7 + (x * 7.0 + number as f32).sin() * 0.05).clamp(0.0, 1.0) };
        let [r, g, b] = [0, 1, 2].map(|c| (dark[c] + (bright[c] - dark[c]) * part) as u8);
        *pixel = Rgb8Pixel { r, g, b };
    }
    picture
}

fn song(number: usize) -> Track {
    const TITLES: [&str; 8] = [
        "Harbor Lights",
        "Slow Orbit",
        "Paper Planes at Dawn",
        "Moss",
        "Second Winter",
        "Glass River",
        "Night Bus Home, Pt. 2 (Live from the Roof)",
        "Tin Roof",
    ];
    const ARTISTS: [&str; 4] = ["Low Tide Club", "Ada Verne", "The Quiet Engines", "Mira Sol"];
    let artists = vec![Artist::new("spotify:artist:a", ARTISTS[number % 4])];
    Track {
        title: TITLES[number % 8].into(),
        artist: api::names(&artists),
        artists,
        album: format!("{} EP", TITLES[(number + 3) % 8]),
        album_id: "al".into(),
        uri: format!("spotify:track:{number}"),
        duration_ms: 150_000 + number as u64 * 7000,
        position: number,
        cover_url: String::new(),
    }
}

fn playlist(number: usize) -> Playlist {
    let name = ["Morning coffee", "Rain on the window", "Gym, but gentle", "Long drives", "Focus"][number % 5];
    Playlist {
        id: format!("p{number}"),
        name: name.into(),
        uri: format!("spotify:playlist:p{number}"),
        cover_url: String::new(),
        large_cover_url: String::new(),
        editable: true,
        by: "you".into(),
    }
}

fn album(number: usize) -> Album {
    Album {
        id: format!("al{number}"),
        name: song(number).album,
        cover_url: String::new(),
        details: "Album \u{b7} 2024 \u{b7} Ada Verne".into(),
    }
}

fn rows(items: Vec<Item>) -> ModelRc<Song> {
    let rows = items.into_iter().enumerate().map(|(i, item)| {
        let row = Song::from(item);
        if matches!(row.kind, RowKind::Section | RowKind::Heading) {
            return row;
        }
        let side = if row.kind == RowKind::Top { TOP_COVER } else { ROW_COVER };
        Song { cover: Image::from_rgb8(cover(i, side as u32)), has_cover: true, ..row }
    });
    Rc::new(VecModel::from_iter(rows)).into()
}

struct Studio {
    window: MainWindow,
    folder: PathBuf,
}

impl Studio {
    fn new() -> Self {
        slint::platform::set_platform(Box::new(Paper)).unwrap();
        let folder = std::env::var_os("PEBBLE_PICTURES")
            .map_or_else(|| std::env::temp_dir().join("pebble-pictures"), PathBuf::from);
        std::fs::create_dir_all(&folder).unwrap();
        let window = MainWindow::new().unwrap();
        window.window().dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
        window.window().set_size(slint::PhysicalSize::new(1180, 760));
        window
            .global::<Painter>()
            .on_sing(|text, sung, bright, dim, light| light::paint(&text, sung, bright, dim, light));
        window.global::<Painter>().on_sign(|sign, press, color, size| {
            Image::from_rgba8_premultiplied(sign::paint(sign, press, color, size.clamp(0, 2000) as u32))
        });
        window
            .global::<Painter>()
            .on_glow(|line, sung, color, width, height| glow::paint(&line, sung, color, width, height, 1.0));
        GALLERY.with_borrow_mut(|g| g.backdrop = glass::Backdrop::new(&cover(0, 64)));
        window.set_cover(Image::from_rgb8(cover(0, 64)));
        window.set_has_cover(true);
        window.set_heart_known(true);
        window.set_liked(true);
        window.set_signed_in(true);
        let playing = song(0);
        let state = State {
            connected: true,
            logged_in: true,
            active: true,
            uri: playing.uri,
            playing: true,
            title: playing.title,
            artist: playing.artist,
            duration_ms: playing.duration_ms,
            position_ms: 61_000,
            volume: 70,
            quality: "Lossless, 24-bit".into(),
            ..State::default()
        };
        show(&window, &state);
        let library = [
            Item::Playlist(playlist(0)),
            Item::Album(album(1)),
            Item::Playlist(playlist(1)),
            Item::Artist(Artist::new("spotify:artist:b", "Ada Verne"), String::new()),
        ];
        let library = library.into_iter().chain((2..5).map(|n| Item::Playlist(playlist(n)))).enumerate();
        let entries = library.map(|(i, item)| PlaylistEntry {
            cover: Image::from_rgb8(cover(i + 1, 44)),
            has_cover: true,
            ..item.into()
        });
        window.set_playlists(Rc::new(VecModel::from_iter(entries)).into());
        Studio { window, folder }
    }

    /// Lets the timers and animations of so many milliseconds run.
    fn wait(&self, ms: u64) {
        for _ in 0..ms / 20 {
            CLOCK.set(CLOCK.get() + 20);
            slint::platform::update_timers_and_animations();
        }
    }

    fn list(&self, kind: ListKind, title: &str, items: Vec<Item>) {
        let songs = items.iter().filter(|i| matches!(i, Item::Song(_))).count();
        self.window.set_list_kind(kind);
        self.window.set_list_title(title.into());
        self.window.set_songs_total(songs as i32);
        self.window.set_songs(rows(items));
    }

    fn draw(&self, name: &str) -> slint::SharedPixelBuffer<slint::Rgba8Pixel> {
        paint_backdrop(&self.window, false);
        show_accents(&self.window, false);
        // Some things are only prepared when they are drawn for the first time.
        let _ = self.window.window().take_snapshot();
        self.wait(1200);
        let picture = self.window.window().take_snapshot().unwrap();
        let file = self.folder.join(format!("{name}.png"));
        image::save_buffer(file, picture.as_bytes(), picture.width(), picture.height(), image::ColorType::Rgba8)
            .unwrap();
        picture
    }
}

#[test]
#[ignore]
fn pictures() {
    let studio = Studio::new();
    let window = &studio.window;
    studio.list(ListKind::Liked, "Liked songs", (0..14).map(|n| Item::Song(song(n))).collect());
    let dark = studio.draw("liked");
    window.global::<Theme>().set_light(true);
    let light = studio.draw("liked-light");
    assert!(dark.as_slice() != light.as_slice());
    window.global::<Theme>().set_light(false);

    window.set_searched(true);
    window.set_search_text("harbor".into());
    let found = vec![
        Item::Top(Box::new(Item::Song(song(0))), String::new()),
        Item::Section(Kind::Songs),
        Item::Song(song(0)),
        Item::Song(song(8)),
        Item::Song(song(16)),
        Item::Section(Kind::Artists),
        Item::Artist(Artist::new("spotify:artist:b", "Harbor & Co"), String::new()),
        Item::Section(Kind::Albums),
        Item::Album(album(5)),
        Item::Section(Kind::Playlists),
        Item::Playlist(playlist(3)),
    ];
    studio.list(ListKind::Search, "Results for \"harbor\"", found);
    studio.draw("search");
    window.set_search_text(SharedString::new());

    window.set_loudness(2);
    window.set_newer("0.16.0".into());
    window.set_update_note("It starts with the next start of Pebble, or now".into());
    studio.list(ListKind::Settings, "Settings", Vec::new());
    studio.draw("settings");
    window.global::<Theme>().set_light(true);
    studio.draw("settings-light");
    window.global::<Theme>().set_light(false);

    studio.list(ListKind::Liked, "Liked songs", (0..14).map(|n| Item::Song(song(n))).collect());
    let words = [
        "The harbor lights are burning low",
        "and every boat is home",
        "",
        "I count the windows on the hill until the last one goes to sleep",
        "and walk back on my own",
        "Hold the line",
        "hold the light",
    ];
    let lines = words.iter().enumerate().map(|(i, text)| Line {
        at_ms: 50_000 + i as u64 * 4000,
        text: (*text).into(),
        words: Vec::new(),
    });
    show_lyrics(window, Lyrics { lines: lines.collect(), synced: true, online: true }, "");
    window.set_lyrics_open(true);
    // The first line stands for the time before anybody sings.
    window.set_lyrics_line(4);
    // The glow is prepared when it is first needed, and seen from the next letter on.
    for sung in [24.0, 25.0, 26.0] {
        window.set_lyrics_sung(sung);
        studio.draw("lyrics");
    }
    let glowing = studio.draw("lyrics");
    window.global::<Theme>().set_glow(false);
    let plain = studio.draw("lyrics-no-glow");
    assert!(glowing.as_slice() != plain.as_slice(), "the words glow");
    window.global::<Theme>().set_glow(true);
    window.set_lyrics_open(false);
    show_large_cover(
        window,
        Some(DynamicImage::ImageRgb8(image::RgbImage::from_raw(640, 640, cover(0, 640).as_bytes().to_vec()).unwrap())),
    );
    window.set_now_lyrics(true);
    window.set_now_open(true);
    studio.draw("song");
}
