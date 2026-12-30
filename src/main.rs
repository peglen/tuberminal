//! tuberminal: search and watch YouTube from the Kitty terminal.
use crossterm::event::{poll, read, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal;
use serde_json::{json, Value};
use std::io::{stdout, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, fs, thread};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

// Colours. RESET keeps the dark background.
const RESET: &str = "\x1b[0;48;2;11;11;18;38;2;215;212;232m";
const PURPLE: &str = "\x1b[38;2;155;89;230m";
const DIM: &str = "\x1b[38;2;130;126;160m";
const LINE: &str = "\x1b[38;2;70;66;100m";
const RED: &str = "\x1b[38;2;230;50;60m";
const PICKED: &str = "\x1b[48;2;40;26;72m";
const BOLD: &str = "\x1b[1m";
const QUALITIES: [u64; 4] = [360, 480, 720, 1080];

// ---------- videos and saved lists ----------

#[derive(Default, Clone)]
struct Video {
    id: String,
    length: String,
    channel: String,
    views: f64,
    stamp: f64,
    title: String,
    description: Option<String>,
}

impl Video {
    fn to_json(&self) -> Value {
        json!({"id": self.id, "length": self.length, "channel": self.channel,
               "views": self.views, "stamp": self.stamp, "title": self.title})
    }
    fn from_json(v: &Value) -> Video {
        let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
        Video { id: s("id"), length: s("length"), channel: s("channel"), title: s("title"),
                views: v["views"].as_f64().unwrap_or(0.0),
                stamp: v["stamp"].as_f64().unwrap_or(0.0), description: None }
    }
}

type Videos = Arc<Mutex<Vec<Video>>>;

fn home_dir() -> PathBuf {
    PathBuf::from(env::var("HOME").unwrap_or_default())
}

fn state_dir() -> PathBuf {
    home_dir().join(".local/state/tuberminal")
}

fn thumb(id: &str) -> PathBuf {
    home_dir().join(".cache/tuberminal").join(format!("{id}.big.jpg"))
}

fn read_json(name: &str) -> Value {
    let text = fs::read_to_string(state_dir().join(name)).unwrap_or_default();
    serde_json::from_str(&text).unwrap_or(Value::Null)
}

fn write_json(name: &str, value: &Value) {
    let _ = fs::create_dir_all(state_dir());
    let _ = fs::write(state_dir().join(name), value.to_string());
}

fn load_list(name: &str) -> Vec<Video> {
    read_json(name).as_array().map(|a| a.iter().map(Video::from_json).collect()).unwrap_or_default()
}

fn save_list(name: &str, list: &[Video]) {
    write_json(name, &Value::Array(list.iter().take(200).map(Video::to_json).collect()));
}

/// Put a video at the top of a list, or remove it if it is already there.
fn toggle(name: &str, video: &Video) -> bool {
    let mut list = load_list(name);
    let had = list.iter().any(|v| v.id == video.id);
    list.retain(|v| v.id != video.id);
    if !had {
        list.insert(0, video.clone());
    }
    save_list(name, &list);
    !had
}

fn remember(video: &Video) {
    let mut list = load_list("history.json");
    list.retain(|v| v.id != video.id);
    list.insert(0, video.clone());
    save_list("history.json", &list);
}

// ---------- yt-dlp, thumbnails, descriptions ----------

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64()
}

/// What yt-dlp should list: a search, or a mix from the history.
fn source(words: &str) -> Vec<String> {
    if words != ":random" {
        return vec![format!("ytsearch30:{words}")];
    }
    let history = load_list("history.json");
    if history.is_empty() {
        return vec!["ytsearch30:popular videos".into()];
    }
    let seed = &history[(now() * 1000.0) as usize % history.len().min(30)].id;
    vec!["--playlist-start".into(), "2".into(), "--playlist-end".into(), "31".into(),
         format!("https://www.youtube.com/watch?v={seed}&list=RD{seed}")]
}

fn fetch(id: &str) {
    let path = thumb(id);
    if path.exists() {
        return;
    }
    let part = path.with_extension("part");
    for name in ["hq720", "mqdefault"] {
        let url = format!("https://i.ytimg.com/vi/{id}/{name}.jpg");
        let ok = Command::new("curl").args(["-sf", "--max-time", "5", "-o"]).arg(&part).arg(url)
            .stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false);
        if ok {
            let _ = fs::rename(&part, &path);
            return;
        }
    }
}

fn output(program: &str, args: &[&str]) -> String {
    Command::new(program).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
}

fn describe(id: &str) -> String {
    let url = format!("https://www.youtube.com/watch?v={id}");
    let page = output("curl", &["-sfL", "--max-time", "5", "-A", "Mozilla/5.0",
                                "-H", "Accept-Language: en", &url]);
    let key = "\"shortDescription\":";
    let found = page.find(key).and_then(|at| {
        serde_json::Deserializer::from_str(&page[at + key.len()..]).into_iter::<String>().next()?.ok()
    });
    let text = found.unwrap_or_else(|| output("yt-dlp",
        &["--no-warnings", "--skip-download", "--print", "%(description|)s", &url]));
    if text.trim().is_empty() { "No description.".into() } else { text.trim().to_string() }
}

// ---------- direct search ----------

/// Find every video in YouTube's reply, in order.
fn renderers<'a>(node: &'a Value, found: &mut Vec<&'a Value>) {
    match node {
        Value::Object(map) => match map.get("videoRenderer") {
            Some(video) => found.push(video),
            None => map.values().for_each(|v| renderers(v, found)),
        },
        Value::Array(list) => list.iter().for_each(|v| renderers(v, found)),
        _ => {}
    }
}

fn text(node: &Value) -> String {
    match node["simpleText"].as_str() {
        Some(t) => t.to_string(),
        None => node["runs"].as_array().into_iter().flatten().filter_map(|r| r["text"].as_str()).collect(),
    }
}

/// Turn "Streamed 2 years ago" into an approximate timestamp.
fn stamp(ago: &str) -> f64 {
    let words: Vec<&str> = ago.split_whitespace().collect();
    for pair in words.windows(2) {
        let Ok(n) = pair[0].parse::<f64>() else { continue };
        for (unit, seconds) in [("second", 1.0), ("minute", 60.0), ("hour", 3600.0), ("day", 86400.0),
                                ("week", 604800.0), ("month", 2592000.0), ("year", 31536000.0)] {
            if pair[1].starts_with(unit) {
                return now() - n * seconds;
            }
        }
    }
    0.0
}

fn parse(reply: &[u8]) -> Option<Vec<Video>> {
    let json: Value = serde_json::from_slice(reply).ok()?;
    let mut found = Vec::new();
    renderers(&json, &mut found);
    Some(found.iter().map(|v| Video {
        id: v["videoId"].as_str().unwrap_or("").into(),
        title: text(&v["title"]),
        channel: text(&v["ownerText"]),
        length: text(&v["lengthText"]),
        views: text(&v["viewCountText"]).chars().filter(char::is_ascii_digit).collect::<String>().parse().unwrap_or(0.0),
        stamp: stamp(&text(&v["publishedTimeText"])),
        description: None,
    }).collect())
}

fn request(words: &str) -> Command {
    let body = json!({"context": {"client": {"clientName": "WEB", "clientVersion": "2.20260101.00.00", "hl": "en"}},
                      "query": words});
    let mut curl = Command::new("curl");
    curl.args(["-sf", "--compressed", "--max-time", "8", "-H", "Content-Type: application/json", "-d"])
        .arg(body.to_string())
        .arg("https://www.youtube.com/youtubei/v1/search?prettyPrint=false")
        .stdin(Stdio::null()).stderr(Stdio::null());
    curl
}

/// Search without yt-dlp.
fn direct(words: &str, thumbs: &mpsc::Sender<String>) -> (Option<Child>, Videos) {
    let videos = Videos::default();
    let Ok(mut child) = request(words).stdout(Stdio::piped()).spawn() else { return (None, videos) };
    let mut out = child.stdout.take().unwrap();
    let (found, thumbs, words) = (videos.clone(), thumbs.clone(), words.to_string());
    thread::spawn(move || {
        let mut reply = Vec::new();
        let _ = std::io::Read::read_to_end(&mut out, &mut reply);
        // Try once more if the connection stalled.
        let list = parse(&reply).or_else(|| parse(&request(&words).output().ok()?.stdout));
        for video in list.unwrap_or_default() {
            let _ = thumbs.send(video.id.clone());
            found.lock().unwrap().push(video);
        }
    });
    (Some(child), videos)
}

// ---------- recommendations and subscriptions (all through curl) ----------

fn subscriptions() -> Vec<String> {
    let saved = read_json("subs.json");
    saved.as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect()
}

/// Subscribe to a channel, or unsubscribe. Returns true if now subscribed.
fn subscribe(channel: &str) -> bool {
    let mut subs = subscriptions();
    let had = subs.iter().any(|c| c == channel);
    subs.retain(|c| c != channel);
    if !had {
        subs.push(channel.to_string());
    }
    write_json("subs.json", &json!(subs));
    !had
}

/// Run several searches at once and add results as each one answers.
/// With a channel name, only that channel's videos are kept.
fn feed(queries: Vec<(String, Option<String>)>, skip: Vec<String>, thumbs: &mpsc::Sender<String>) -> Videos {
    let videos = Videos::default();
    for (words, channel) in queries {
        let (found, skip, thumbs) = (videos.clone(), skip.clone(), thumbs.clone());
        thread::spawn(move || {
            let Ok(reply) = request(&words).output() else { return };
            let wanted = parse(&reply.stdout).unwrap_or_default().into_iter()
                .filter(|v| channel.as_ref().map_or(true, |c| &v.channel == c))
                .filter(|v| !skip.contains(&v.id))
                .take(8);
            for video in wanted {
                let mut list = found.lock().unwrap();
                if !list.iter().any(|v| v.id == video.id) {
                    let _ = thumbs.send(video.id.clone());
                    list.push(video);
                }
            }
        });
    }
    videos
}

/// Search for things like what you watched, liked and subscribed to.
fn recommend(thumbs: &mpsc::Sender<String>) -> Videos {
    let history = load_list("history.json");
    let liked = load_list("liked.json");
    let subs = subscriptions();
    let mut at = (now() * 1000.0) as usize; // changes the picks each time
    let mut queries = Vec::new();
    for _ in 0..3 {
        if !history.is_empty() {
            queries.push((history[at % history.len().min(20)].title.clone(), None));
            at += 7;
        }
    }
    if !liked.is_empty() {
        queries.push((liked[at % liked.len()].channel.clone(), None));
    }
    if !subs.is_empty() {
        let name = subs[at % subs.len()].clone();
        queries.push((name.clone(), Some(name)));
    }
    if queries.is_empty() {
        queries.push(("popular videos".into(), None));
    }
    feed(queries, history.into_iter().map(|v| v.id).collect(), thumbs)
}

fn subscription_feed(thumbs: &mpsc::Sender<String>) -> Videos {
    let queries = subscriptions().into_iter().map(|c| (c.clone(), Some(c))).collect();
    feed(queries, Vec::new(), thumbs)
}

/// Start listing; results are added to the list as yt-dlp prints them.
fn start(words: &str, thumbs: &mpsc::Sender<String>) -> (Option<Child>, Videos) {
    if words != ":random" {
        return direct(words, thumbs);
    }
    let videos = Videos::default();
    let child = Command::new("yt-dlp")
        .args(["--flat-playlist", "--lazy-playlist", "--no-warnings",
               "--extractor-args", "youtubetab:approximate_date", "--print",
               "%(id)s\t%(duration_string|)s\t%(channel|)s\t%(view_count|0)s\t%(timestamp|0)s\t%(title)s"])
        .args(source(words))
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return (None, videos) };
    let out = child.stdout.take().unwrap();
    let (found, thumbs) = (videos.clone(), thumbs.clone());
    thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let p: Vec<&str> = line.splitn(6, '\t').collect();
            if p.len() < 6 {
                continue;
            }
            let _ = thumbs.send(p[0].to_string());
            found.lock().unwrap().push(Video {
                id: p[0].into(), length: p[1].into(), channel: p[2].into(),
                views: p[3].parse().unwrap_or(0.0), stamp: p[4].parse().unwrap_or(0.0),
                title: p[5].into(), description: None,
            });
        }
    });
    (Some(child), videos)
}

// ---------- mpv, controlled through its socket ----------

fn socket() -> PathBuf {
    let dir = env::var("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(|_| state_dir());
    dir.join("tuberminal-mpv.sock")
}

fn mpv(command: Value) -> Option<Value> {
    let mut stream = UnixStream::connect(socket()).ok()?;
    stream.set_read_timeout(Some(Duration::from_millis(200))).ok()?;
    writeln!(stream, "{}", json!({"command": command, "request_id": 7})).ok()?;
    for line in BufReader::new(stream).lines() {
        let reply: Value = serde_json::from_str(&line.ok()?).ok()?;
        if reply["request_id"] == 7 {
            return Some(reply["data"].clone());
        }
    }
    None
}

fn detached(args: &[&str]) {
    let child = Command::new("setsid").arg("-f").args(args)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    if let Ok(mut child) = child {
        let _ = child.wait();
    }
}

/// Reuse the open mpv window, or start one.
fn play(video: &Video, quality: u64) {
    remember(video);
    let url = format!("https://www.youtube.com/watch?v={}", video.id);
    let format = format!("bv*[height<={quality}]+ba/b");
    if mpv(json!(["set_property", "ytdl-format", format])).is_some() {
        mpv(json!(["loadfile", url]));
        mpv(json!(["set_property", "pause", false]));
    } else {
        detached(&["mpv", "--force-window=immediate", "--keep-open=yes",
                   &format!("--input-ipc-server={}", socket().display()),
                   &format!("--ytdl-format={format}"), &url]);
    }
}

#[derive(Default, Clone, PartialEq)]
struct Player {
    open: bool,
    paused: bool,
    position: u64,
    duration: u64,
    volume: u64,
}

fn player() -> Player {
    let get = |name: &str| mpv(json!(["get_property", name]));
    let Some(volume) = get("volume") else { return Player::default() };
    let number = |v: Option<Value>| v.and_then(|v| v.as_f64()).unwrap_or(0.0) as u64;
    Player { open: true, volume: volume.as_f64().unwrap_or(0.0) as u64,
             paused: get("pause").and_then(|v| v.as_bool()).unwrap_or(false),
             position: number(get("time-pos")), duration: number(get("duration")) }
}

// ---------- text helpers ----------

/// Cut text to a number of terminal columns.
fn fit(text: &str, width: usize) -> String {
    let mut used = 0;
    text.chars()
        .filter(|c| !c.is_control())
        .take_while(|c| {
            used += c.width().unwrap_or(0);
            used <= width
        })
        .collect()
}

fn short(n: f64) -> String {
    for (unit, size) in [("B", 1e9), ("M", 1e6), ("K", 1e3)] {
        if n >= size {
            return format!("{}{unit}", format!("{:.1}", n / size).trim_end_matches(".0"));
        }
    }
    format!("{n:.0}")
}

fn age(stamp: f64) -> String {
    let days = (now() - stamp) / 86400.0;
    if stamp == 0.0 {
        return String::new();
    }
    for (name, size) in [("year", 365.0), ("month", 30.0), ("week", 7.0), ("day", 1.0)] {
        if days >= size {
            let n = (days / size) as u64;
            return format!("{n} {name}{} ago", if n > 1 { "s" } else { "" });
        }
    }
    "today".into()
}

fn info(v: &Video) -> String {
    [v.channel.clone(), format!("{} views", short(v.views)), age(v.stamp)]
        .into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("  •  ")
}

fn clock(s: u64) -> String {
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

fn put(row: usize, col: usize, text: &str) {
    print!("\x1b[{row};{col}H{text}{RESET}");
}

fn frame(x: usize, top: usize, width: usize, bottom: usize, color: &str) {
    let line = "─".repeat(width - 2);
    put(top, x, &format!("{color}╭{line}╮"));
    for row in top + 1..bottom {
        put(row, x, &format!("{color}│"));
        put(row, x + width - 1, &format!("{color}│"));
    }
    put(bottom, x, &format!("{color}╰{line}╯"));
}

// ---------- screen ----------

#[derive(PartialEq, Clone, Copy)]
enum Page { Search, Home, History, Liked, Playlist, Subs, Settings }

const MENU: [(Page, &str, &str); 7] = [
    (Page::Search, "⌕", "Search"), (Page::Home, "⌂", "Home"), (Page::History, "◷", "History"),
    (Page::Liked, "♥", "Liked"), (Page::Playlist, "≡", "Playlists"), (Page::Subs, "★", "Subs"), (Page::Settings, "⚙", "Settings"),
];

struct App {
    page: Page,
    before: Page,
    query: String,
    videos: Videos,
    process: Option<Child>,
    selected: usize,
    scroll: usize,
    preview_focus: bool,
    typing: Option<String>,
    command: Option<String>,
    quality: u64,
    message: String,
    player: Player,
    thumbs: mpsc::Sender<String>,
    size: (usize, usize),
    image: Option<(PathBuf, String)>,
}

impl App {
    fn list(&self) -> Vec<Video> {
        self.videos.lock().unwrap().clone()
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.process.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn open(&mut self, page: Page) {
        self.stop();
        if page != self.page {
            self.before = self.page;
        }
        self.page = page;
        (self.selected, self.scroll, self.preview_focus) = (0, 0, false);
        self.videos = Videos::default();
        match page {
            Page::Search if !self.query.is_empty() => self.run(),
            Page::Search => self.typing = Some(String::new()),
            Page::Home => self.videos = recommend(&self.thumbs),
            Page::Subs => self.videos = subscription_feed(&self.thumbs),
            Page::Settings => {}
            _ => {
                let name = match page {
                    Page::History => "history.json",
                    Page::Liked => "liked.json",
                    _ => "playlist.json",
                };
                let list = load_list(name);
                for v in &list {
                    let _ = self.thumbs.send(v.id.clone());
                }
                self.videos = Arc::new(Mutex::new(list));
            }
        }
    }

    fn run(&mut self) {
        self.stop();
        (self.process, self.videos) = start(&self.query, &self.thumbs);
        (self.selected, self.scroll, self.preview_focus) = (0, 0, false);
    }
}

fn icat(place: Option<&(PathBuf, String)>) {
    let mut c = Command::new("kitten");
    c.args(["icat", "--clear", "--stdin=no"]);
    if let Some((path, at)) = place {
        c.args(["--transfer-mode=memory", "--scale-up"]).arg(format!("--place={at}")).arg(path);
    }
    let _ = c.status();
}

fn render(app: &mut App) {
    let (c, r) = terminal::size().unwrap_or((120, 35));
    let (cols, rows) = ((c as usize).max(70), (r as usize).max(20));
    print!("\x1b[?2026h");
    if app.size != (cols, rows) {
        icat(None);
        app.size = (cols, rows);
        app.image = None;
    }
    print!("{RESET}");
    for row in 1..=rows {
        print!("\x1b[{row};1H\x1b[2K");
    }
    let videos = app.list();
    let side = if cols >= 100 { 18 } else { 0 };
    let list_w = (cols - side) * 42 / 100;
    let list_x = side + 2;
    let view_x = side + list_w + 4;
    let view_w = cols - view_x;
    let rule = |row: usize, x: usize, width: usize, color: &str| put(row, x, &format!("{color}{}", "─".repeat(width)));

    // header
    put(1, 2, &format!("{RED}▐▶▌{RESET}  {BOLD}Tuberminal"));
    let status = match (app.player.open, app.player.paused) {
        (false, _) => "Idle",
        (true, true) => "Paused",
        (true, false) => "Playing...",
    };
    let right = format!("{status}  │  Vol: {}%", if app.player.open { app.player.volume } else { 100 });
    put(1, cols.saturating_sub(right.width() + 2), &format!("{PURPLE}●{RESET} {right}"));
    rule(2, 2, cols - 2, PURPLE);

    // sidebar
    if side > 0 {
        for (i, (page, icon, name)) in MENU.iter().enumerate() {
            let row = 5 + i * 2;
            let style = if *page == app.page { PICKED } else { "" };
            put(row, 2, &format!("{style}  {icon}  {name:<11}"));
        }
        for row in 3..rows - 1 {
            put(row, side + 1, &format!("{LINE}│"));
        }
    }

    // search box
    let color = if app.typing.is_some() { PURPLE } else { LINE };
    frame(list_x, 3, list_w, 5, color);
    let text = app.typing.as_ref().map(|t| format!("{t}▏")).unwrap_or_else(|| app.query.clone());
    put(4, list_x + 2, &format!("⌕  {}", fit(&text, list_w - 7)));

    // list: five rows for each video
    let visible = ((rows - 9) / 5).max(1);
    let first = app.selected / visible * visible;
    if app.page == Page::Settings {
        put(7, list_x + 2, &format!("{BOLD}Video quality: {PURPLE}{}p", app.quality));
        put(9, list_x + 2, &format!("{DIM}Press Enter to change it."));
    } else if videos.is_empty() {
        let loading = app.process.as_mut().is_some_and(|p| matches!(p.try_wait(), Ok(None)));
        let text = if loading { "" } else { "Nothing here yet." };
        put(7, list_x + 2, &format!("{DIM}{text}"));
    }
    for (i, v) in videos.iter().enumerate().skip(first).take(visible) {
        let row = 6 + (i - first) * 5;
        let picked = i == app.selected;
        if picked {
            frame(list_x, row, list_w, row + 4, PURPLE);
        }
        let number = format!("{}. ", i + 1);
        let room = list_w.saturating_sub(16 + number.len()).max(10);
        let title = textwrap::wrap(&v.title, room);
        put(row + 1, list_x + 2, &format!("{BOLD}{number}{}", fit(title.first().map_or("", |s| s), room)));
        put(row + 1, list_x + list_w - 2 - v.length.width(), &v.length);
        if let Some(second) = title.get(1) {
            put(row + 2, list_x + 2 + number.len(), &fit(second, room));
            put(row + 3, list_x + 2, &format!("{DIM}{}", fit(&info(v), list_w - 4)));
        } else {
            put(row + 2, list_x + 2, &format!("{DIM}{}", fit(&info(v), list_w - 4)));
        }
    }
    rule(rows - 3, list_x, list_w, LINE);
    let pages = videos.len().div_ceil(visible).max(1);
    let spinning = app.process.as_mut().is_some_and(|p| matches!(p.try_wait(), Ok(None)));
    let pager = format!("{} / {pages}  {PURPLE}▲ ▼", first / visible + 1);
    put(rows - 2, list_x + list_w / 2 - 5, &pager);
    if spinning {
        let frames: Vec<char> = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏".chars().collect();
        put(rows - 2, list_x, &format!("{PURPLE}{} Searching", frames[(now() * 10.0) as usize % 10]));
    }
    for row in 3..rows - 1 {
        put(row, view_x - 2, &format!("{LINE}│"));
    }

    // preview
    let mut image = None;
    if let Some(v) = videos.get(app.selected) {
        let channel = fit(&v.channel, view_w / 3);
        put(3, view_x, &format!("{BOLD}{}", fit(&v.title, view_w.saturating_sub(channel.width() + 3))));
        put(3, view_x + view_w - channel.width(), &format!("{PURPLE}{channel}"));
        let height = ((rows - 4) / 2).clamp(5, (view_w * 9 / 32).max(5));
        if thumb(&v.id).exists() {
            image = Some((thumb(&v.id), format!("{view_w}x{height}@{}x3", view_x - 1)));
        }
        // controls follow the video that mpv is playing
        let row = 5 + height;
        let p = &app.player;
        let button = if p.open && !p.paused { "❚❚" } else { "▶ " };
        let time = if p.open { format!("{} / {}", clock(p.position), clock(p.duration)) } else { format!("00:00 / {}", v.length) };
        let bar = view_w.saturating_sub(time.len() + 14).max(5);
        let done = if p.duration > 0 { (bar as u64 * p.position / p.duration).min(bar as u64) as usize } else { 0 };
        put(row, view_x, &format!("{button}   {time}   {PURPLE}{}{LINE}{}", "━".repeat(done), "━".repeat(bar - done)));
        put(row, view_x + view_w - 4, "♪  ⛶");
        rule(row + 1, view_x, view_w, if app.preview_focus { PURPLE } else { LINE });

        let text = v.description.as_deref().filter(|d| !d.is_empty()).unwrap_or("Loading description...");
        let lines: Vec<String> = text.lines()
            .flat_map(|p| textwrap::wrap(p, view_w).into_iter().map(|l| l.into_owned()).collect::<Vec<_>>())
            .collect();
        let top = row + 3;
        let space = (rows - 5).saturating_sub(top).max(1);
        app.scroll = app.scroll.min(lines.len().saturating_sub(space));
        for (i, line) in lines.iter().skip(app.scroll).take(space).enumerate() {
            put(top + i, view_x, &fit(line, view_w));
        }
        put(rows - 4, view_x, &format!("— {} {PURPLE}♥", fit(&v.channel, view_w - 4)));
        rule(rows - 3, view_x, view_w, LINE);
    }

    // footer
    rule(rows - 1, 2, cols - 2, PURPLE);
    if let Some(command) = &app.command {
        put(rows, 1, &format!("{command}▏"));
    } else if !app.message.is_empty() {
        put(rows, 2, &fit(&app.message, cols - 3));
    } else {
        let keys = [("/", "Search"), ("↑/↓", "Navigate"), ("Enter", "Play"), ("Space", "Pause"), ("b", "Back"),
                    ("h", "Home"), ("l", "Liked"), ("p", "Playlists"), ("s", "Settings"), ("q", "Quit")];
        let mut x = 2;
        for (key, name) in keys {
            let width = key.width() + name.width() + 4;
            if x + width > cols {
                break;
            }
            put(rows, x, &format!("{PURPLE}{key}{RESET} : {name}"));
            x += width;
        }
    }
    let _ = stdout().flush();
    if image != app.image {
        icat(image.as_ref());
        app.image = image;
    }
    print!("\x1b[?2026l");
    let _ = stdout().flush();
}

// ---------- keys ----------

/// Act on a ":" command or a search. false means quit.
fn enter(app: &mut App, words: String) -> bool {
    if words == ":q" || words == ":quit" {
        return false;
    }
    let videos = app.list();
    if let Some(Ok(n)) = words.strip_prefix(':').map(str::parse::<usize>) {
        app.selected = n.saturating_sub(1).min(videos.len().saturating_sub(1));
        app.scroll = 0;
    } else if words == ":random" || words == ":recommend" {
        app.open(Page::Home);
    } else if words == ":subs" {
        app.open(Page::Subs);
    } else if words.starts_with(':') {
        if let Some(v) = videos.get(app.selected) {
            let url = format!("https://www.youtube.com/watch?v={}", v.id);
            match words.as_str() {
                ":yank" => {
                    let child = Command::new("xclip").args(["-selection", "clipboard"]).stdin(Stdio::piped()).spawn();
                    if let Ok(mut child) = child {
                        if let Some(mut input) = child.stdin.take() {
                            let _ = input.write_all(url.as_bytes());
                        }
                        let _ = child.wait();
                        app.message = "Link copied.".into();
                    }
                }
                ":open" => detached(&["xdg-open", &url]),
                ":audio" => detached(&["mpv", "--no-video", "--force-window=yes", &url]),
                _ => app.message = format!("Unknown command: {words}"),
            }
        }
    } else if !words.is_empty() {
        app.page = Page::Search;
        app.query = words;
        app.run();
    }
    true
}

/// false means quit.
fn handle(app: &mut App, k: KeyEvent, digits: &mut (String, Instant)) -> bool {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl && k.code == KeyCode::Char('c') {
        return false;
    }
    app.message.clear();
    let editing_command = app.command.is_some();
    if let Some(buffer) = app.command.as_mut().or(app.typing.as_mut()) {
        let (mut entered, mut close) = (None, false);
        match k.code {
            KeyCode::Esc => close = true,
            KeyCode::Enter => entered = Some(buffer.trim().to_string()),
            KeyCode::Backspace => {
                buffer.pop();
                close = editing_command && buffer.is_empty();
            }
            KeyCode::Char('u') if ctrl => buffer.clear(),
            KeyCode::Char(c) if !ctrl => buffer.push(c),
            _ => {}
        }
        if close || entered.is_some() {
            app.command = None;
            app.typing = None;
        }
        return entered.map_or(true, |words| enter(app, words));
    }

    let videos = app.list();
    let current = videos.get(app.selected);
    let last = videos.len().saturating_sub(1);
    let before = app.selected;
    match k.code {
        KeyCode::Char('q') => return false,
        KeyCode::Char(':') => app.command = Some(":".into()),
        KeyCode::Char('/') => app.typing = Some(app.query.clone()),
        KeyCode::Char('b') | KeyCode::Esc => app.open(app.before),
        KeyCode::Char('h') => app.open(Page::Home),
        KeyCode::Char('H') => app.open(Page::History),
        KeyCode::Char('l') => app.open(Page::Liked),
        KeyCode::Char('p') => app.open(Page::Playlist),
        KeyCode::Char('s') => app.open(Page::Settings),
        KeyCode::Char('c') => app.open(Page::Subs),
        KeyCode::Char('S') => {
            if let Some(v) = current {
                let added = subscribe(&v.channel);
                app.message = format!("{} {}", if added { "Subscribed to" } else { "Unsubscribed from" }, v.channel);
            }
        }
        KeyCode::Char('L') | KeyCode::Char('a') => {
            if let Some(v) = current {
                let (file, name) = if k.code == KeyCode::Char('L') { ("liked.json", "Liked") } else { ("playlist.json", "playlist") };
                let added = toggle(file, v);
                app.message = format!("{} {name}: {}", if added { "Added to" } else { "Removed from" }, v.title);
            }
        }
        KeyCode::Tab => app.preview_focus = !app.preview_focus,
        KeyCode::Char('j') | KeyCode::Down if app.preview_focus => app.scroll += 1,
        KeyCode::Char('k') | KeyCode::Up if app.preview_focus => app.scroll = app.scroll.saturating_sub(1),
        KeyCode::Char('j') | KeyCode::Down => app.selected = (before + 1).min(last),
        KeyCode::Char('k') | KeyCode::Up => app.selected = before.saturating_sub(1),
        KeyCode::Char('g') => app.selected = 0,
        KeyCode::Char('G') => app.selected = last,
        KeyCode::Char(c) if c.is_ascii_digit() => {
            if digits.1.elapsed() >= Duration::from_secs(1) {
                digits.0.clear();
            }
            digits.0.push(c);
            digits.1 = Instant::now();
            let valid = |d: &str| d.parse::<usize>().ok().filter(|n| (1..=videos.len()).contains(n));
            if valid(&digits.0).is_none() {
                digits.0 = c.to_string();
            }
            if let Some(n) = valid(&digits.0) {
                app.selected = n - 1;
            }
        }
        KeyCode::Char(' ') => { mpv(json!(["cycle", "pause"])); }
        KeyCode::Left => { mpv(json!(["seek", -5])); }
        KeyCode::Right => { mpv(json!(["seek", 5])); }
        KeyCode::Char('+') | KeyCode::Char('=') => { mpv(json!(["add", "volume", 5])); }
        KeyCode::Char('-') => { mpv(json!(["add", "volume", -5])); }
        KeyCode::Char('f') => { mpv(json!(["cycle", "fullscreen"])); }
        KeyCode::Enter if app.page == Page::Settings => {
            let at = QUALITIES.iter().position(|q| *q == app.quality).unwrap_or(3);
            app.quality = QUALITIES[(at + 1) % QUALITIES.len()];
            write_json("settings.json", &json!({"quality": app.quality}));
        }
        KeyCode::Enter => {
            if let Some(v) = current {
                play(v, app.quality);
            }
        }
        _ => {}
    }
    if app.selected != before {
        app.scroll = 0;
    }
    true
}

fn main() -> std::io::Result<()> {
    fs::create_dir_all(home_dir().join(".cache/tuberminal"))?;
    fs::create_dir_all(state_dir())?;
    // Eight background workers download thumbnails.
    let (thumbs, queue) = mpsc::channel::<String>();
    let queue = Arc::new(Mutex::new(queue));
    for _ in 0..8 {
        let queue = queue.clone();
        thread::spawn(move || loop {
            let next = queue.lock().unwrap().recv();
            match next {
                Ok(id) => fetch(&id),
                Err(_) => break,
            }
        });
    }
    // One thread watches mpv so that the screen never waits for it.
    let status = Arc::new(Mutex::new(Player::default()));
    let shared = status.clone();
    thread::spawn(move || loop {
        let latest = player();
        *shared.lock().unwrap() = latest;
        thread::sleep(Duration::from_millis(500));
    });

    let mut app = App {
        page: Page::Search, before: Page::Search,
        query: env::args().skip(1).collect::<Vec<_>>().join(" "),
        videos: Videos::default(), process: None, selected: 0, scroll: 0, preview_focus: false,
        typing: None, command: None,
        quality: read_json("settings.json")["quality"].as_u64().unwrap_or(1080),
        message: String::new(), player: Player::default(), thumbs, size: (0, 0), image: None,
    };

    terminal::enable_raw_mode()?; // Ctrl+Z is just a key here, so it cannot suspend
    print!("\x1b[?1049h\x1b[?25l");
    app.open(Page::Search);

    let (tx, rx) = mpsc::channel::<(String, String)>();
    let mut digits = (String::new(), Instant::now());
    let mut drawn = String::new();
    loop {
        app.player = status.lock().unwrap().clone();
        for (id, text) in rx.try_iter() {
            if let Some(v) = app.videos.lock().unwrap().iter_mut().find(|v| v.id == id) {
                v.description = Some(text);
            }
        }
        // Redraw only when something on screen has changed.
        let videos = app.list();
        let current = videos.get(app.selected);
        let running = app.process.as_mut().is_some_and(|p| matches!(p.try_wait(), Ok(None)));
        let p = &app.player;
        let state = format!("{:?}", (
            (videos.len(), app.selected, app.scroll, app.preview_focus, app.page as u8, &app.typing, &app.command),
            (app.quality, &app.message, terminal::size().ok(), p.open, p.paused, p.position, p.duration, p.volume),
            current.map(|v| (&v.description, thumb(&v.id).exists())),
            running.then(|| (now() * 10.0) as u64),
        ));
        if state != drawn && !poll(Duration::ZERO)? {
            render(&mut app);
            drawn = state;
        }

        if !poll(Duration::from_millis(50))? {
            // Ask for this description and the next one ahead of time.
            for v in app.videos.lock().unwrap().iter_mut().skip(app.selected).take(2) {
                if v.description.is_none() {
                    v.description = Some(String::new());
                    let (tx, id) = (tx.clone(), v.id.clone());
                    thread::spawn(move || tx.send((id.clone(), describe(&id))));
                }
            }
            continue;
        }
        if let Event::Key(k) = read()? {
            if k.kind == KeyEventKind::Press && !handle(&mut app, k, &mut digits) {
                break;
            }
        }
    }

    app.stop();
    icat(None);
    print!("\x1b[0m\x1b[?25h\x1b[?1049l");
    stdout().flush()?;
    terminal::disable_raw_mode()
}
