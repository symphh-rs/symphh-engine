//! Jellyfin's groups on the network: which there are, and the line a member
//! of one is on. What to make of it all is for `together` to say.
//!
//! What is asked of the server goes as calls of their own, one after the
//! other. What it has to say comes on a web socket only, and who is not on it
//! is not in the group: the server takes a member out a moment after their
//! line is gone. Seen in Jellyfin 12.4.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use rustls::pki_types::ServerName;
use serde::Deserialize;
use serde_json::{Value, json};
use tungstenite::client::IntoClientRequest as _;
use tungstenite::{Message, WebSocket};

use super::jellyfin::Client;
use super::parse_iso8601;
use crate::config::{Repeat, SourceConfig, SourceKind};
use crate::library::Track;
use crate::together::{Ask, Entry, Group, Look, News, Order, Reason, Refusal, SECOND, Shared, State, Ticks, What};

/// How long the line may take to come about.
const DIALS: Duration = Duration::from_secs(10);
/// How long a look at the line waits for something to be there.
const LISTENS: Duration = Duration::from_millis(150);
/// The server lets go of a line it has heard nothing on for a minute. It
/// answers each of these.
const SAY_ALIVE: Duration = Duration::from_secs(30);
/// How long it has for that when the line may be dead. So it is when this
/// thread has not run for a while: the phone had the app asleep.
const PROBE: Duration = if cfg!(test) { Duration::from_millis(700) } else { Duration::from_secs(5) };
const ASLEEP: Duration = Duration::from_secs(5);
/// How long until a lost line is made again, longer after each try.
const AGAIN: Duration = if cfg!(test) { Duration::from_millis(50) } else { Duration::from_secs(1) };
const AGAIN_AT_MOST: Duration = Duration::from_secs(15);
/// The server's time is asked for a few times at first, and then now and then.
const LOOKS: u32 = 6;
const LOOK_SOON: Duration = Duration::from_millis(250);
const LOOK_AGAIN: Duration = Duration::from_secs(30);

/// Asks one server which groups there are on it. Kept from one question to
/// the next, so that the connection is as well.
pub struct Groups {
    client: Client,
    source_id: String,
}

impl Groups {
    /// `None` for a source that has no groups.
    pub fn on(source: &SourceConfig) -> Result<Option<Self>> {
        Ok(client_of(source)?.map(|client| Self { client, source_id: source.id.clone() }))
    }

    /// The groups this user may join. `None` where the account may have
    /// nothing to do with groups, or the server knows of none.
    pub fn list(&self) -> Result<Option<Vec<Group>>> {
        match self.client.read("/SyncPlay/List") {
            Ok(bytes) => {
                let groups: Vec<GroupSent> = serde_json::from_slice(&bytes).context("The server's groups could not be read")?;
                Ok(Some(groups.into_iter().map(|group| group.on(&self.source_id)).collect()))
            }
            Err(ureq::Error::StatusCode(403 | 404)) => Ok(None),
            Err(err) => Err(anyhow!("asking for the groups: {err}")),
        }
    }

    /// Songs by their ids, for those a group plays and the library does not
    /// have.
    pub fn songs(&self, ids: &[String]) -> Result<Vec<Track>> {
        let mut songs = Vec::new();
        for some in ids.chunks(100) {
            songs.extend(self.client.tracks(&self.source_id, some)?);
        }
        Ok(songs)
    }
}

fn client_of(source: &SourceConfig) -> Result<Option<Client>> {
    let SourceKind::Jellyfin { url, user_id, .. } = &source.kind else { return Ok(None) };
    Ok(Some(Client::for_source(&source.id, url, user_id)?.hurried()))
}

/// A member's line to the server, and what is asked of the server meanwhile.
/// It is made again whenever it breaks. Dropped, it is closed.
pub struct Line {
    news: Mutex<Receiver<News>>,
    asks: Sender<Ask>,
    state: Arc<Standing>,
}

#[derive(Default)]
struct Standing {
    /// Nobody wants the line any more.
    gone: AtomicBool,
    stands: AtomicBool,
    /// The server has this member in a group.
    inside: AtomicBool,
    /// See whether the line still stands.
    probe: AtomicBool,
}

impl Standing {
    fn is(flag: &AtomicBool) -> bool {
        flag.load(Ordering::Relaxed)
    }

    /// Wait, but not once the line is no longer wanted, or `or` says so.
    fn sleep(&self, time: Duration, or: impl Fn() -> bool) {
        let began = Instant::now();
        while began.elapsed() < time && !Self::is(&self.gone) && !or() {
            std::thread::sleep(Duration::from_millis(50).min(time));
        }
    }
}

impl Line {
    /// Begin to connect to the server of this source, which has to be a
    /// Jellyfin. `News::Connected` tells when the line stands.
    pub fn open(source: &SourceConfig) -> Result<Self> {
        let client = client_of(source)?.context("This source has no groups")?;
        Self::with(client, source.id.clone())
    }

    fn with(client: Client, source_id: String) -> Result<Self> {
        let (client, state) = (Arc::new(client), Arc::<Standing>::default());
        let (tell, news) = channel();
        let (asks, asked) = channel();
        let thread = |name: &str, run: Box<dyn FnOnce() + Send>| std::thread::Builder::new().name(name.into()).spawn(run);
        {
            let (client, state, tell) = (client.clone(), state.clone(), tell.clone());
            thread("group-line", Box::new(move || keep_line(&client, &source_id, &state, &tell)))?;
        }
        {
            let (client, state, tell) = (client.clone(), state.clone(), tell.clone());
            thread("group-clock", Box::new(move || keep_time(&client, &state, &tell)))?;
        }
        {
            let state = state.clone();
            thread("group-asks", Box::new(move || pass_on(&client, &state, &asked, &tell)))?;
        }
        Ok(Self { news: Mutex::new(news), asks, state })
    }

    /// The next thing the server has said, if there is anything new.
    pub fn next(&self) -> Option<News> {
        self.news.lock().unwrap_or_else(PoisonError::into_inner).try_recv().ok()
    }

    pub fn tell(&self, ask: Ask) {
        let _ = self.asks.send(ask);
    }

    /// The app was asleep, and the line may have died meanwhile.
    pub fn look_alive(&self) {
        self.state.probe.store(true, Ordering::Relaxed);
    }

    /// Leave the group, and let go of the line.
    pub fn leave(self) {
        self.tell(Ask::Leave);
    }
}

impl Drop for Line {
    fn drop(&mut self) {
        self.state.gone.store(true, Ordering::Relaxed);
    }
}

// ---- The line ----------------------------------------------------------------

/// What the line runs over.
enum Wire {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Wire {
    fn tcp(&self) -> &TcpStream {
        match self {
            Self::Plain(tcp) => tcp,
            Self::Tls(tls) => &tls.sock,
        }
    }
}

impl Read for Wire {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.read(into),
            Self::Tls(tls) => tls.read(into),
        }
    }
}

impl Write for Wire {
    fn write(&mut self, from: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.write(from),
            Self::Tls(tls) => tls.write(from),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(tcp) => tcp.flush(),
            Self::Tls(tls) => tls.flush(),
        }
    }
}

fn dial(base: &str, auth: &str) -> Result<WebSocket<Wire>> {
    let (secure, rest) = match base.split_once("://") {
        Some(("https", rest)) => (true, rest),
        Some(("http", rest)) => (false, rest),
        _ => bail!("{base} is no address of a server"),
    };
    let mut request = format!("{}://{rest}/socket", if secure { "wss" } else { "ws" }).into_client_request()?;
    request.headers_mut().insert("Authorization", auth.parse().context("the sign-in cannot be sent")?);
    let host = request.uri().host().context("the address names no server")?.trim_matches(['[', ']']).to_string();
    let port = request.uri().port_u16().unwrap_or(if secure { 443 } else { 80 });

    let mut last = anyhow!("{host} has no address");
    let mut reached = None;
    for address in (host.as_str(), port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, DIALS) {
            Ok(tcp) => {
                reached = Some(tcp);
                break;
            }
            Err(err) => last = err.into(),
        }
    }
    let tcp = reached.ok_or(last)?;
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(DIALS))?;
    tcp.set_write_timeout(Some(DIALS))?;
    let wire = if secure {
        // The same as for every other call: rustls by aws-lc, with Mozilla's roots.
        let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connection = rustls::ClientConnection::new(Arc::new(config), ServerName::try_from(host)?)?;
        Wire::Tls(Box::new(rustls::StreamOwned::new(connection, tcp)))
    } else {
        Wire::Plain(tcp)
    };
    let (line, _) = tungstenite::client(request, wire).map_err(|err| anyhow!("the server takes no line: {err}"))?;
    line.get_ref().tcp().set_read_timeout(Some(LISTENS))?;
    Ok(line)
}

fn keep_line(client: &Client, source_id: &str, state: &Standing, tell: &Sender<News>) {
    let mut wait = AGAIN;
    while !Standing::is(&state.gone) {
        state.probe.store(false, Ordering::Relaxed);
        let began = Instant::now();
        let over = dial(client.base(), client.auth()).and_then(|line| listen(line, source_id, state, tell));
        state.stands.store(false, Ordering::Relaxed);
        state.inside.store(false, Ordering::Relaxed);
        if Standing::is(&state.gone) {
            return;
        }
        if let Err(err) = over {
            log::warn!("the line to the group: {err:#}");
        }
        if tell.send(News::Lost).is_err() {
            return;
        }
        if began.elapsed() > SAY_ALIVE {
            wait = AGAIN;
        }
        // Somebody who has just opened the app does not want to wait.
        state.sleep(wait, || Standing::is(&state.probe));
        wait = (wait * 2).min(AGAIN_AT_MOST);
    }
}

/// Pass on what is said on the line until it breaks, or is no longer wanted.
fn listen(mut line: WebSocket<Wire>, source_id: &str, state: &Standing, tell: &Sender<News>) -> Result<()> {
    let (mut said, mut heard, mut looked) = (Instant::now(), Instant::now(), Instant::now());
    let mut answers_by = None;
    loop {
        if Standing::is(&state.gone) {
            let _ = line.close(None);
            let _ = line.flush();
            return Ok(());
        }
        match line.read() {
            Ok(Message::Text(text)) => {
                (heard, answers_by) = (Instant::now(), None);
                if !state.stands.load(Ordering::Relaxed) && kind_of(&text).as_deref() == Some("ForceKeepAlive") {
                    // The first thing it says once it has taken note of the line.
                    state.stands.store(true, Ordering::Relaxed);
                    tell.send(News::Connected)?;
                } else if let Some(news) = news_of(&text, source_id) {
                    match news {
                        News::Joined(_) => state.inside.store(true, Ordering::Relaxed),
                        News::Out => state.inside.store(false, Ordering::Relaxed),
                        _ => {}
                    }
                    tell.send(news)?;
                }
            }
            Ok(Message::Close(_)) => bail!("the server has closed it"),
            Ok(_) => heard = Instant::now(),
            Err(tungstenite::Error::Io(err)) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
            Err(err) => return Err(err.into()),
        }
        let slept = looked.elapsed() > ASLEEP;
        looked = Instant::now();
        if state.probe.swap(false, Ordering::Relaxed) || slept {
            answers_by.get_or_insert(Instant::now() + PROBE);
            said = Instant::now() - SAY_ALIVE;
        }
        if answers_by.is_some_and(|by| Instant::now() > by) || heard.elapsed() > SAY_ALIVE * 2 {
            bail!("nobody answers on it any more");
        }
        if said.elapsed() >= SAY_ALIVE {
            line.send(Message::text(r#"{"MessageType":"KeepAlive"}"#))?;
            said = Instant::now();
        }
    }
}

/// Ask the server for its time, and tell it how long that takes: by this it
/// says how far ahead of a start everybody hears of it.
fn keep_time(client: &Client, state: &Standing, tell: &Sender<News>) {
    let (mut looks, mut told, mut took) = (0, false, VecDeque::new());
    while !Standing::is(&state.gone) {
        if !Standing::is(&state.stands) {
            (looks, told) = (0, false);
            state.sleep(LOOK_SOON, || Standing::is(&state.stands));
            continue;
        }
        let asked = Instant::now();
        match client.read("/GetUtcTime").map_err(anyhow::Error::from).and_then(|bytes| time_sent(&bytes)) {
            Ok((came, went)) => {
                let answered = Instant::now();
                took.push_back(answered - asked);
                if took.len() > 8 {
                    took.pop_front();
                }
                if tell.send(News::Time(Look { asked, came, went, answered })).is_err() {
                    return;
                }
                looks += 1;
            }
            Err(err) => log::warn!("asking the server for its time: {err:#}"),
        }
        let inside = Standing::is(&state.inside);
        if inside && let Some(quickest) = took.iter().min() {
            let ping = (quickest.as_millis() / 2).max(1) as u64;
            told = client.ask("/SyncPlay/Ping", Some(&json!({ "Ping": ping }))).is_ok();
        }
        let wait = if looks < LOOKS { LOOK_SOON } else { LOOK_AGAIN };
        // Who has just come in is taken for slow until it says otherwise.
        state.sleep(wait, || !Standing::is(&state.stands) || (Standing::is(&state.inside) && !told && !inside));
    }
}

/// Pass on what is asked of the server, one after the other.
fn pass_on(client: &Client, state: &Standing, asked: &Receiver<Ask>, tell: &Sender<News>) {
    while let Ok(ask) = asked.recv() {
        // All that is left to say on leaving is that.
        if Standing::is(&state.gone) && ask != Ask::Leave {
            continue;
        }
        let (path, body) = said(&ask);
        let say = || client.ask(&format!("/SyncPlay/{path}"), body.as_ref());
        // Said twice, songs would be added twice, and two songs skipped.
        let once = matches!(ask, Ask::New { .. } | Ask::Add { .. } | Ask::Next(_) | Ask::Previous(_));
        let answer = match say() {
            Err(err) if !once && !matches!(err, ureq::Error::StatusCode(_)) => say(),
            answer => answer,
        };
        let Err(err) = answer else { continue };
        log::warn!("telling the group's server {path}: {err}");
        let why = match err {
            ureq::Error::StatusCode(401 | 403) => Refusal::Forbidden,
            err => Refusal::Failed(err.to_string()),
        };
        if tell.send(News::Refused { ask, why }).is_err() {
            return;
        }
    }
}

// ---- In the server's words ------------------------------------------------------

/// The call for this, and what goes with it.
fn said(ask: &Ask) -> (&'static str, Option<Value>) {
    let word = |entry: &str, when: Ticks, place: Duration| {
        json!({ "PlaylistItemId": entry, "When": iso(when), "PositionTicks": ticks(place), "IsPlaying": false })
    };
    let (path, body) = match ask {
        Ask::New { name } => ("New", json!({ "GroupName": name })),
        Ask::Join(group) => ("Join", json!({ "GroupId": group })),
        Ask::Leave => return ("Leave", None),
        Ask::Share { songs, at, place } => (
            "SetNewQueue",
            json!({ "PlayingQueue": songs, "PlayingItemPosition": at, "StartPositionTicks": ticks(*place) }),
        ),
        Ask::Add { songs, next } => ("Queue", json!({ "ItemIds": songs, "Mode": if *next { "QueueNext" } else { "Queue" } })),
        Ask::Current(entry) => ("SetPlaylistItem", json!({ "PlaylistItemId": entry })),
        Ask::Move { entry, to } => ("MovePlaylistItem", json!({ "PlaylistItemId": entry, "NewIndex": to })),
        Ask::Remove(entry) => (
            "RemoveFromPlaylist",
            json!({ "PlaylistItemIds": [entry], "ClearPlaylist": false, "ClearPlayingItem": false }),
        ),
        Ask::Play => return ("Unpause", None),
        Ask::Pause => return ("Pause", None),
        Ask::Seek(to) => ("Seek", json!({ "PositionTicks": ticks(*to) })),
        Ask::Next(entry) => ("NextItem", json!({ "PlaylistItemId": entry })),
        Ask::Previous(entry) => ("PreviousItem", json!({ "PlaylistItemId": entry })),
        Ask::Repeat(repeat) => {
            let mode = match repeat {
                Repeat::Off => "RepeatNone",
                Repeat::All => "RepeatAll",
                Repeat::One => "RepeatOne",
            };
            ("SetRepeatMode", json!({ "Mode": mode }))
        }
        Ask::Shuffle(on) => ("SetShuffleMode", json!({ "Mode": if *on { "Shuffle" } else { "Sorted" } })),
        Ask::Buffering { entry, when, place } => ("Buffering", word(entry, *when, *place)),
        Ask::Ready { entry, when, place } => ("Ready", word(entry, *when, *place)),
        Ask::IgnoreWait(on) => ("SetIgnoreWait", json!({ "IgnoreWait": on })),
    };
    (path, Some(body))
}

fn ticks(time: Duration) -> Ticks {
    (time.as_nanos() / 100) as Ticks
}

fn place(ticks: Option<Ticks>) -> Duration {
    Duration::from_nanos(ticks.unwrap_or(0).max(0) as u64 * 100)
}

/// A time as the server writes it, to the last of its ticks.
fn ticks_of(text: &str) -> Option<Ticks> {
    let digits: String = text.split_once('.').map_or("", |(_, rest)| rest).chars().take_while(char::is_ascii_digit).take(7).collect();
    let part: Ticks = if digits.is_empty() { 0 } else { format!("{digits:0<7}").parse().ok()? };
    Some(parse_iso8601(text)? * SECOND + part)
}

fn iso(ticks: Ticks) -> String {
    let (secs, part) = (ticks.div_euclid(SECOND), ticks.rem_euclid(SECOND));
    let (days, secs) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // The date of a day, by Howard Hinnant's algorithm: the year begins in
    // March, so that the day that is not always there comes last.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{part:07}Z", secs / 3600, secs / 60 % 60, secs % 60)
}

/// An id as the library has it. The server writes them with dashes or without.
fn plain(id: &str) -> String {
    id.chars().filter(|c| *c != '-').collect::<String>().to_lowercase()
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct TimeSent {
    request_reception_time: String,
    response_transmission_time: String,
}

fn time_sent(bytes: &[u8]) -> Result<(Ticks, Ticks)> {
    let sent: TimeSent = serde_json::from_slice(bytes)?;
    let read = |text: &str| ticks_of(text).with_context(|| format!("{text} is no time"));
    Ok((read(&sent.request_reception_time)?, read(&sent.response_transmission_time)?))
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Envelope {
    message_type: String,
    #[serde(default)]
    data: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Update {
    r#type: String,
    #[serde(default)]
    data: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct GroupSent {
    group_id: String,
    #[serde(default)]
    group_name: String,
    state: StateSent,
    #[serde(default)]
    participants: Vec<String>,
}

impl GroupSent {
    fn on(self, source_id: &str) -> Group {
        Group {
            source_id: source_id.to_string(),
            id: plain(&self.group_id),
            name: self.group_name.trim().to_string(),
            people: self.participants,
            state: self.state.into(),
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
enum StateSent {
    Idle,
    Waiting,
    Paused,
    Playing,
}

impl From<StateSent> for State {
    fn from(sent: StateSent) -> Self {
        match sent {
            StateSent::Idle => Self::Idle,
            StateSent::Waiting => Self::Waiting,
            StateSent::Paused => Self::Paused,
            StateSent::Playing => Self::Playing,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct StateUpdate {
    state: StateSent,
    #[serde(default)]
    reason: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct QueueSent {
    reason: String,
    last_update: String,
    #[serde(default)]
    playlist: Vec<EntrySent>,
    playing_item_index: i64,
    start_position_ticks: Option<Ticks>,
    #[serde(default)]
    is_playing: bool,
    #[serde(default)]
    shuffle_mode: String,
    #[serde(default)]
    repeat_mode: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct EntrySent {
    item_id: String,
    playlist_item_id: String,
}

impl QueueSent {
    fn read(self) -> Option<Shared> {
        let entry = |sent: &EntrySent| Entry { id: plain(&sent.playlist_item_id), song: plain(&sent.item_id) };
        Some(Shared {
            reason: match self.reason.as_str() {
                "NewPlaylist" => Reason::New,
                "SetCurrentItem" => Reason::Current,
                "NextItem" => Reason::Next,
                "PreviousItem" => Reason::Previous,
                "RemoveItems" => Reason::Removed,
                "MoveItem" => Reason::Moved,
                "Queue" => Reason::Added,
                "QueueNext" => Reason::AddedNext,
                _ => Reason::Mode,
            },
            changed: ticks_of(&self.last_update)?,
            entries: self.playlist.iter().map(entry).collect(),
            at: usize::try_from(self.playing_item_index).ok(),
            place: place(self.start_position_ticks),
            plays: self.is_playing,
            shuffled: self.shuffle_mode == "Shuffle",
            repeat: match self.repeat_mode.as_str() {
                "RepeatOne" => Repeat::One,
                "RepeatAll" => Repeat::All,
                _ => Repeat::Off,
            },
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct CommandSent {
    playlist_item_id: String,
    when: String,
    position_ticks: Option<Ticks>,
    command: String,
    emitted_at: String,
}

impl CommandSent {
    fn read(self) -> Option<Order> {
        Some(Order {
            what: match self.command.as_str() {
                "Unpause" => What::Play,
                "Pause" => What::Pause,
                "Seek" => What::Seek,
                "Stop" => What::Stop,
                _ => return None,
            },
            entry: plain(&self.playlist_item_id),
            when: ticks_of(&self.when)?,
            place: place(self.position_ticks),
            given: ticks_of(&self.emitted_at)?,
        })
    }
}

fn kind_of(text: &str) -> Option<String> {
    serde_json::from_str::<Envelope>(text).ok().map(|message| message.message_type)
}

/// What a message of the server's has to say about groups, if anything.
fn news_of(text: &str, source_id: &str) -> Option<News> {
    let Envelope { message_type, data } = serde_json::from_str(text).ok()?;
    let name = |data: Value| data.as_str().map(str::to_string);
    match message_type.as_str() {
        "SyncPlayCommand" => serde_json::from_value::<CommandSent>(data).ok()?.read().map(News::Order),
        "SyncPlayGroupUpdate" => {
            let Update { r#type, data } = serde_json::from_value(data).ok()?;
            Some(match r#type.as_str() {
                "GroupJoined" => News::Joined(serde_json::from_value::<GroupSent>(data).ok()?.on(source_id)),
                "UserJoined" => News::Came(name(data)?),
                "UserLeft" => News::Went(name(data)?),
                "GroupLeft" | "NotInGroup" => News::Out,
                "GroupDoesNotExist" => News::Gone,
                "LibraryAccessDenied" => News::Denied,
                "StateUpdate" => {
                    let StateUpdate { state, reason } = serde_json::from_value(data).ok()?;
                    News::State { state: state.into(), why: reason }
                }
                "PlayQueue" => News::Queue(serde_json::from_value::<QueueSent>(data).ok()?.read()?),
                _ => return None,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::Mutex;

    use super::*;
    use crate::sources::StandIn;
    use crate::together::{Entry, State};

    const GROUP: &str = "0b1f6f7c6b8f4b0c9d3c1f2e3d4c5b6a";

    /// A Jellyfin server as far as groups go: it writes down what it is told,
    /// and says on the line what a test has it say.
    struct Room {
        base: String,
        told: Arc<Mutex<Vec<String>>>,
        lines: Arc<Mutex<Vec<WebSocket<TcpStream>>>>,
    }

    impl Room {
        fn open(refuses: &'static str) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}/music", listener.local_addr().unwrap());
            let (told, lines) = (Arc::<Mutex<Vec<String>>>::default(), Arc::<Mutex<Vec<_>>>::default());
            let (kept, held) = (told.clone(), lines.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let (kept, held) = (kept.clone(), held.clone());
                    std::thread::spawn(move || Self::serve(stream.unwrap(), refuses, &kept, &held));
                }
            });
            Self { base, told, lines }
        }

        fn serve(mut stream: TcpStream, refuses: &str, told: &Mutex<Vec<String>>, lines: &Mutex<Vec<WebSocket<TcpStream>>>) {
            let mut head = [0; 2048];
            let read = stream.peek(&mut head).unwrap();
            let first = String::from_utf8_lossy(&head[..read]).into_owned();
            if first.to_lowercase().contains("upgrade: websocket") {
                told.lock().unwrap().push(first);
                let line = tungstenite::accept(stream).unwrap();
                line.get_ref().set_read_timeout(Some(Duration::from_millis(20))).unwrap();
                lines.lock().unwrap().push(line);
                return;
            }
            let mut request = Vec::new();
            let mut piece = [0; 4096];
            loop {
                let read = stream.read(&mut piece).unwrap_or(0);
                request.extend_from_slice(&piece[..read]);
                let text = String::from_utf8_lossy(&request);
                let length = text.to_lowercase().split("content-length: ").nth(1).and_then(|rest| rest.lines().next()?.parse().ok());
                if read == 0 || text.split_once("\r\n\r\n").is_some_and(|(_, body)| body.len() >= length.unwrap_or(0)) {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).into_owned();
            let asked = request.lines().next().unwrap_or_default().to_string();
            let answer = if asked.contains("/GetUtcTime") {
                let now = iso(server_now());
                StandIn::json(&format!(r#"{{"RequestReceptionTime":"{now}","ResponseTransmissionTime":"{now}"}}"#))
            } else {
                told.lock().unwrap().push(request);
                let status = if !refuses.is_empty() && asked.contains(refuses) { "403 Forbidden" } else { "204 No Content" };
                format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            };
            let _ = stream.write_all(answer.as_bytes());
        }

        fn line(&self) -> Line {
            Line::with(Client::stand_in(&self.base), "src".into()).unwrap()
        }

        /// Say something on the newest line.
        fn say(&self, text: &str) {
            until(|| !self.lines.lock().unwrap().is_empty());
            self.lines.lock().unwrap().last_mut().unwrap().send(Message::text(text)).unwrap();
        }

        /// What is heard on the newest line.
        fn hears(&self) -> String {
            let mut heard = String::new();
            until(|| match self.lines.lock().unwrap().last_mut().unwrap().read() {
                Ok(message) => {
                    heard = message.to_string();
                    true
                }
                Err(_) => false,
            });
            heard
        }

        /// The first line and the body of what it was told, but for the pings.
        fn told(&self) -> Vec<String> {
            let told = self.told.lock().unwrap();
            let posts = told.iter().filter(|request| request.starts_with("POST") && !request.contains("/Ping"));
            posts.map(|request| {
                let (head, body) = request.split_once("\r\n\r\n").unwrap();
                format!("{} {body}", head.split(' ').nth(1).unwrap())
            }).collect()
        }
    }

    fn server_now() -> Ticks {
        (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() / 100) as Ticks
    }

    fn until(mut done: impl FnMut() -> bool) {
        let began = Instant::now();
        while !done() {
            assert!(began.elapsed() < Duration::from_secs(10), "it never comes");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Wait for the next news that is not about the time.
    fn next(line: &Line) -> News {
        let mut found = None;
        until(|| {
            found = found.take().or_else(|| line.next().filter(|news| !matches!(news, News::Time(_))));
            found.is_some()
        });
        found.unwrap()
    }

    #[test]
    fn times_go_there_and_back_to_the_last_tick() {
        for (text, ticks) in [
            ("1970-01-01T00:00:00.0000000Z", 0),
            ("2027-01-01T19:05:33.1234567Z", 17_988_303_331_234_567),
            ("2028-02-29T23:59:59.9999999Z", 18_354_815_999_999_999),
        ] {
            assert_eq!((iso(ticks).as_str(), ticks_of(text)), (text, Some(ticks)));
        }
        // The server leaves out zeros at the end, and the whole part with none.
        assert_eq!(ticks_of("1970-01-01T00:00:01.25Z"), Some(12_500_000));
        assert_eq!(ticks_of("1970-01-01T00:00:01Z"), Some(10_000_000));
        assert_eq!(ticks_of("soon"), None);
    }

    #[test]
    fn every_wish_has_its_call() {
        let secs = Duration::from_secs(90);
        let word = |ask: Ask| {
            let (path, body) = said(&ask);
            format!("{path} {}", body.map(|body| body.to_string()).unwrap_or_default())
        };
        let there = r#"{"IsPlaying":false,"PlaylistItemId":"e1","PositionTicks":900000000,"When":"1970-01-01T00:00:01.0000000Z"}"#;
        for (ask, right) in [
            (Ask::New { name: "sam's group".into() }, r#"New {"GroupName":"sam's group"}"#.to_string()),
            (Ask::Join("g".into()), r#"Join {"GroupId":"g"}"#.into()),
            (Ask::Leave, "Leave ".into()),
            (
                Ask::Share { songs: vec!["a".into(), "b".into()], at: 1, place: secs },
                r#"SetNewQueue {"PlayingItemPosition":1,"PlayingQueue":["a","b"],"StartPositionTicks":900000000}"#.into(),
            ),
            (Ask::Add { songs: vec!["a".into()], next: true }, r#"Queue {"ItemIds":["a"],"Mode":"QueueNext"}"#.into()),
            (Ask::Add { songs: vec!["a".into()], next: false }, r#"Queue {"ItemIds":["a"],"Mode":"Queue"}"#.into()),
            (Ask::Current("e1".into()), r#"SetPlaylistItem {"PlaylistItemId":"e1"}"#.into()),
            (Ask::Move { entry: "e1".into(), to: 4 }, r#"MovePlaylistItem {"NewIndex":4,"PlaylistItemId":"e1"}"#.into()),
            (
                Ask::Remove("e1".into()),
                r#"RemoveFromPlaylist {"ClearPlayingItem":false,"ClearPlaylist":false,"PlaylistItemIds":["e1"]}"#.into(),
            ),
            (Ask::Play, "Unpause ".into()),
            (Ask::Pause, "Pause ".into()),
            (Ask::Seek(secs), r#"Seek {"PositionTicks":900000000}"#.into()),
            (Ask::Next("e1".into()), r#"NextItem {"PlaylistItemId":"e1"}"#.into()),
            (Ask::Previous("e1".into()), r#"PreviousItem {"PlaylistItemId":"e1"}"#.into()),
            (Ask::Repeat(Repeat::One), r#"SetRepeatMode {"Mode":"RepeatOne"}"#.into()),
            (Ask::Shuffle(true), r#"SetShuffleMode {"Mode":"Shuffle"}"#.into()),
            (Ask::Buffering { entry: "e1".into(), when: 10_000_000, place: secs }, format!("Buffering {there}")),
            (Ask::Ready { entry: "e1".into(), when: 10_000_000, place: secs }, format!("Ready {there}")),
            (Ask::IgnoreWait(true), r#"SetIgnoreWait {"IgnoreWait":true}"#.into()),
        ] {
            assert_eq!(word(ask), right);
        }
    }

    /// What `Line` makes of a message of the server's.
    fn heard(text: &str) -> Option<News> {
        news_of(text, "src")
    }

    fn update(kind: &str, data: &str) -> String {
        format!(r#"{{"MessageId":"m","MessageType":"SyncPlayGroupUpdate","Data":{{"GroupId":"{GROUP}","Type":"{kind}","Data":{data}}}}}"#)
    }

    #[test]
    fn what_the_server_says_is_understood() {
        let info = format!(
            r#"{{"GroupId":"{GROUP}","GroupName":"sam's group","State":"Waiting","Participants":["sam","noor"],"LastUpdatedAt":"2027-01-01T19:05:33Z"}}"#
        );
        let Some(News::Joined(group)) = heard(&update("GroupJoined", &info)) else { panic!() };
        let people = vec!["sam".to_string(), "noor".into()];
        assert_eq!(group, Group { source_id: "src".into(), id: GROUP.into(), name: "sam's group".into(), people, state: State::Waiting });
        assert!(matches!(heard(&update("UserJoined", r#""noor""#)), Some(News::Came(name)) if name == "noor"));
        assert!(matches!(heard(&update("UserLeft", r#""noor""#)), Some(News::Went(name)) if name == "noor"));
        for (kind, right) in [("GroupLeft", "Out"), ("NotInGroup", "Out"), ("GroupDoesNotExist", "Gone"), ("LibraryAccessDenied", "Denied")] {
            assert_eq!(format!("{:?}", heard(&update(kind, r#""""#)).unwrap()), right);
        }
        let state = heard(&update("StateUpdate", r#"{"State":"Waiting","Reason":"Buffer"}"#));
        assert!(matches!(state, Some(News::State { state: State::Waiting, why }) if why == "Buffer"));
        // A newer server may say what is not known here, and others talk on the line too.
        assert!(heard(&update("SomethingNew", "{}")).is_none());
        assert!(heard(r#"{"MessageType":"UserDataChanged","Data":{"UserId":"x"}}"#).is_none());
        assert!(heard("not even JSON").is_none());
    }

    #[test]
    fn a_queue_is_understood_whichever_way_its_ids_are_written() {
        let queue = heard(&update(
            "PlayQueue",
            r#"{"Reason":"NextItem","LastUpdate":"1970-01-01T00:00:02Z","Playlist":[
                {"ItemId":"5D1C4B3A-0000-1111-2222-333344445555","PlaylistItemId":"a0000000000000000000000000000001"},
                {"ItemId":"6d1c4b3a000011112222333344445555","PlaylistItemId":"a0000000-0000-0000-0000-000000000002"}],
               "PlayingItemIndex":1,"StartPositionTicks":25000000,"IsPlaying":true,"ShuffleMode":"Shuffle","RepeatMode":"RepeatAll"}"#,
        ));
        let Some(News::Queue(queue)) = queue else { panic!("{queue:?}") };
        let entry = |n: u8, song: &str| Entry { id: format!("a000000000000000000000000000000{n}"), song: song.into() };
        assert_eq!(
            queue,
            Shared {
                reason: Reason::Next,
                changed: 20_000_000,
                entries: vec![entry(1, "5d1c4b3a000011112222333344445555"), entry(2, "6d1c4b3a000011112222333344445555")],
                at: Some(1),
                place: Duration::from_millis(2500),
                plays: true,
                shuffled: true,
                repeat: Repeat::All,
            }
        );
        let empty = heard(&update(
            "PlayQueue",
            r#"{"Reason":"RemoveItems","LastUpdate":"1970-01-01T00:00:02Z","Playlist":[],"PlayingItemIndex":-1,
               "StartPositionTicks":0,"IsPlaying":false,"ShuffleMode":"Sorted","RepeatMode":"RepeatNone"}"#,
        ));
        assert!(matches!(empty, Some(News::Queue(Shared { reason: Reason::Removed, at: None, .. }))));
    }

    #[test]
    fn an_order_is_understood() {
        let order = |command: &str, place: &str| {
            heard(&format!(
                r#"{{"MessageType":"SyncPlayCommand","Data":{{"GroupId":"{GROUP}","PlaylistItemId":"{GROUP}","When":"1970-01-01T00:00:03Z",
                   "PositionTicks":{place},"Command":"{command}","EmittedAt":"1970-01-01T00:00:02.5Z"}}}}"#
            ))
        };
        let Some(News::Order(play)) = order("Unpause", "15000000") else { panic!() };
        let place = Duration::from_millis(1500);
        assert_eq!(play, Order { what: What::Play, entry: GROUP.into(), when: 30_000_000, place, given: 25_000_000 });
        for (command, what) in [("Pause", What::Pause), ("Seek", What::Seek), ("Stop", What::Stop)] {
            assert!(matches!(order(command, "null"), Some(News::Order(order)) if order.what == what && order.place.is_zero()));
        }
    }

    #[test]
    fn a_line_stands_once_the_server_listens_on_it() {
        let room = Room::open("");
        let line = room.line();
        until(|| !room.lines.lock().unwrap().is_empty());
        {
            let told = room.told.lock().unwrap();
            assert!(told[0].starts_with("GET /music/socket HTTP/1.1"), "{}", told[0]);
            assert!(told[0].to_lowercase().contains("\r\nauthorization: mediabrowser client="), "{}", told[0]);
        }
        std::thread::sleep(Duration::from_millis(100));
        assert!(line.next().is_none(), "the server would not say who joined yet");
        room.say(r#"{"MessageType":"ForceKeepAlive","Data":60}"#);
        assert!(matches!(next(&line), News::Connected));
        // The time is asked for at once.
        until(|| matches!(line.next(), Some(News::Time(look)) if (look.came - server_now()).abs() < 10_000_000));
        // What is asked for arrives in the order it was asked for.
        line.tell(Ask::Join("g".into()));
        line.tell(Ask::Play);
        line.tell(Ask::Seek(Duration::from_secs(1)));
        until(|| room.told().len() == 3);
        let told = room.told();
        assert_eq!(told[0], r#"/music/SyncPlay/Join {"GroupId":"g"}"#);
        assert_eq!(told[1].trim(), "/music/SyncPlay/Unpause");
        assert!(told[2].starts_with("/music/SyncPlay/Seek"));
        room.say(&update("UserJoined", r#""noor""#));
        assert!(matches!(next(&line), News::Came(_)));
    }

    #[test]
    fn the_server_hears_how_long_a_word_takes_as_soon_as_one_is_in() {
        let room = Room::open("");
        let line = room.line();
        room.say(r#"{"MessageType":"ForceKeepAlive","Data":60}"#);
        assert!(matches!(next(&line), News::Connected));
        let pings = || room.told.lock().unwrap().iter().filter(|request| request.contains("/SyncPlay/Ping")).count();
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(pings(), 0, "outside of a group it would answer that one is in none");
        room.say(&update("GroupJoined", &format!(r#"{{"GroupId":"{GROUP}","GroupName":"g","State":"Idle","Participants":["me"]}}"#)));
        until(|| pings() > 0);
    }

    #[test]
    fn a_line_that_breaks_is_told_and_made_again() {
        let room = Room::open("");
        let line = room.line();
        room.say(r#"{"MessageType":"ForceKeepAlive","Data":60}"#);
        assert!(matches!(next(&line), News::Connected));
        drop(room.lines.lock().unwrap().pop());
        assert!(matches!(next(&line), News::Lost));
        room.say(r#"{"MessageType":"ForceKeepAlive","Data":60}"#);
        assert!(matches!(next(&line), News::Connected));
    }

    #[test]
    fn a_line_is_asked_whether_it_still_stands() {
        let room = Room::open("");
        let line = room.line();
        room.say(r#"{"MessageType":"ForceKeepAlive","Data":60}"#);
        assert!(matches!(next(&line), News::Connected));
        // The phone wakes up. It is asked at once, and not in half a minute.
        line.look_alive();
        assert_eq!(room.hears(), r#"{"MessageType":"KeepAlive"}"#);
        room.say(r#"{"MessageType":"KeepAlive"}"#);
        std::thread::sleep(PROBE + Duration::from_millis(300));
        assert!(!matches!(line.next(), Some(News::Lost)));
        // And if nobody answers, it is made anew.
        line.look_alive();
        assert!(matches!(next(&line), News::Lost));
    }

    #[test]
    fn one_leaves_before_the_line_is_let_go() {
        let room = Room::open("");
        let line = room.line();
        room.say(r#"{"MessageType":"ForceKeepAlive","Data":60}"#);
        assert!(matches!(next(&line), News::Connected));
        line.leave();
        until(|| room.told().len() == 1);
        assert_eq!(room.told()[0].trim(), "/music/SyncPlay/Leave");
        // The line is closed.
        until(|| matches!(room.lines.lock().unwrap().last_mut().unwrap().read(), Ok(Message::Close(_)) | Err(tungstenite::Error::ConnectionClosed)));
    }

    #[test]
    fn what_the_account_may_not_do_is_told_apart_from_what_failed() {
        let room = Room::open("/New");
        let line = room.line();
        room.say(r#"{"MessageType":"ForceKeepAlive","Data":60}"#);
        assert!(matches!(next(&line), News::Connected));
        line.tell(Ask::New { name: "x".into() });
        assert!(matches!(next(&line), News::Refused { ask: Ask::New { .. }, why: Refusal::Forbidden }));
        // A server that is not there.
        let gone = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let line = Line::with(Client::stand_in(&format!("http://{gone}")), "src".into()).unwrap();
        assert!(matches!(next(&line), News::Lost));
        line.tell(Ask::Pause);
        // The line is tried again meanwhile. On Windows that is over first, as
        // it takes its time to say that nobody is there.
        let said = std::iter::repeat_with(|| next(&line)).find(|news| !matches!(news, News::Lost));
        assert!(matches!(said, Some(News::Refused { ask: Ask::Pause, why: Refusal::Failed(_) })));
    }

    #[test]
    fn the_groups_are_listed_where_the_account_may_see_them() {
        let list = |answer: String| {
            let server = StandIn::start(answer);
            let groups = Groups { client: Client::stand_in(&server.base), source_id: "src".into() };
            let listed = groups.list();
            assert_eq!(server.asked_for(), ["GET /SyncPlay/List HTTP/1.1"]);
            listed
        };
        let one = list(StandIn::json(
            r#"[{"GroupId":"0B1F6F7C-6B8F-4B0C-9D3C-1F2E3D4C5B6A","GroupName":"sam's group","State":"Playing","Participants":["sam"],"LastUpdatedAt":"x"}]"#,
        ));
        let right = Group { source_id: "src".into(), id: GROUP.into(), name: "sam's group".into(), people: vec!["sam".into()], state: State::Playing };
        assert_eq!(one.unwrap(), Some(vec![right]));
        assert_eq!(list(StandIn::json("[]")).unwrap(), Some(Vec::new()));
        for cannot in ["403 Forbidden", "404 Not Found"] {
            assert_eq!(list(format!("HTTP/1.1 {cannot}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")).unwrap(), None, "{cannot}");
        }
        assert!(list("HTTP/1.1 500 Oops\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".into()).is_err());
    }

    #[test]
    fn songs_that_are_not_in_the_library_are_looked_up() {
        let server = StandIn::start(StandIn::json(r#"{"Items":[{"Id":"i1","Name":"Burn"}],"TotalRecordCount":1}"#));
        let groups = Groups { client: Client::stand_in(&server.base), source_id: "src".into() };
        let ids: Vec<String> = (0..120).map(|n| format!("i{n}")).collect();
        let found = groups.songs(&ids).unwrap();
        assert_eq!((found[0].title.as_str(), found[0].source_id.as_str()), ("Burn", "src"));
        // Not all in one address, which some servers would find too long.
        let asked = server.asked_for();
        assert_eq!(asked.len(), 2);
        assert!(asked[0].contains("Ids=i0,i1,") && asked[1].contains("Ids=i100,"), "{asked:?}");
    }

    #[test]
    fn only_a_jellyfin_server_has_groups() {
        let folder = SourceConfig::new("l".into(), crate::config::SourceKind::Local { path: "/music".into() });
        assert!(Groups::on(&folder).unwrap().is_none());
    }
}
