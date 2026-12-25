//! Where the audio of a track comes from, unless it has been downloaded.
//!
//! A track is separate from its audio. The first step gives it a YouTube video,
//! unless it already names one, and the second gives that video a stream.
//!
//! Use only a full recording from YouTube. Surface unavailable or restricted
//! tracks to the caller so the app can explain the problem without playing a
//! clip.
//!
//! YouTube distrusts some networks and refuses anonymous playback there. Audio
//! then takes another [`Route`]. After too many questions, such as searches, it
//! stops answering them as well. Then the tunnel asks, see [`Questions`].

use crate::models::SavedTrack;
use crate::tunnel::{Profile, Tunnel};
use crate::youtube::{AudioStream, AudioUnavailable, Innertube, Web, refusal};
use anyhow::{Context, Result, anyhow, bail, ensure};
use bytes::Bytes;
use futures::future::BoxFuture;
use reqwest::{Request, Response, StatusCode, header};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::net::{IpAddr, UdpSocket};
use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{Notify, OnceCell};
use tokio::time::timeout;

fn stream_is_current(uri: &str, now: SystemTime) -> bool {
    let Ok(url) = url::Url::parse(uri) else {
        return false;
    };
    let Some((_, expires)) = url.query_pairs().find(|(k, _)| k == "expire") else {
        return true;
    };
    let seconds = now
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    expires
        .parse::<u64>()
        .is_ok_and(|when| when > seconds.saturating_add(30))
}

/// Ways to ask YouTube for a song, starting with the one that needs the least.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Direct,
    /// Accepted from most addresses that are refused over TCP.
    Http3,
    /// Leaves from another address. Only if the user enabled it.
    Tunnel,
}

/// Networks are usually refused for days, and asking again costs little.
const DETOUR_MEMORY: Duration = Duration::from_secs(30 * 60);

/// This device's own address towards the internet, over IPv4 and IPv6. It
/// changes with the network.
type Network = [Option<IpAddr>; 2];

fn network() -> Network {
    let ways = [
        ("0.0.0.0:0", "8.8.8.8:53"),
        ("[::]:0", "[2001:4860:4860::8888]:53"),
    ];
    ways.map(|(any, server)| {
        let socket = UdpSocket::bind(any).ok()?;
        // The system only chooses the way there. Nothing is sent.
        socket.connect(server).ok()?;
        Some(socket.local_addr().ok()?.ip())
    })
}

/// An enabled tunnel. It connects when first needed.
struct TunnelRoute {
    profile: Profile,
    open: OnceCell<OpenTunnel>,
    /// When it did not connect for the last time.
    failed: Mutex<Option<Instant>>,
}

struct OpenTunnel {
    http: reqwest::Client,
    yt: Innertube,
    /// Closes when dropped.
    _tunnel: Tunnel,
}

impl TunnelRoute {
    fn new(profile: Profile) -> Self {
        Self {
            profile,
            open: OnceCell::new(),
            failed: Mutex::default(),
        }
    }

    async fn open(&self) -> Result<&OpenTunnel> {
        let asked = Instant::now();
        // Without a box, the task of every song would keep room for this.
        let connect = || Box::pin(self.connect(asked));
        self.open.get_or_try_init(connect).await.map_err(|e| {
            log::warn!("tunnel: {e:#}");
            AudioUnavailable::TunnelDown.into()
        })
    }

    async fn connect(&self, asked: Instant) -> Result<OpenTunnel> {
        // Those who waited for the same attempt share its failure.
        let failed = *self.failed.lock().unwrap();
        ensure!(failed.is_none_or(|at| at < asked), "still no connection");
        let tunnel = Tunnel::open(&self.profile).await.inspect_err(|_| {
            *self.failed.lock().unwrap() = Some(Instant::now());
        })?;
        let http = tunnel.client(crate::http::builder()?)?;
        Ok(OpenTunnel {
            yt: Innertube::new(http.clone()),
            http,
            _tunnel: tunnel,
        })
    }

    async fn audio_stream(&self, video_id: &str) -> Result<AudioStream> {
        let yt = &self.open().await?.yt;
        match yt.audio_stream(video_id).await {
            // The network changed since the last song, and with it went the
            // connection of this request. The next one is new.
            Err(e) if !e.is::<AudioUnavailable>() => yt.audio_stream(video_id).await,
            result => result,
        }
    }

    async fn ask(&self, question: &Request) -> Result<Response> {
        let http = &self.open().await?.http;
        let answer = match http.execute(copy(question)).await {
            // The same goes for this one.
            Err(e) if !e.is_timeout() => http.execute(copy(question)).await,
            answer => answer,
        }?;
        match refusal(answer.status(), answer.headers()) {
            Some(refusal) => Err(refusal.into()),
            None => Ok(answer),
        }
    }
}

fn copy(question: &Request) -> Request {
    question.try_clone().expect("a question is not a stream")
}

type TunnelSlot = Mutex<Option<Arc<TunnelRoute>>>;

/// Asks the websites of YouTube. When they refuse to answer this address, the
/// tunnel asks. For a while, it then does so at once: the refusal ends some
/// time after the last request.
struct Questions {
    http: reqwest::Client,
    tunnel: Arc<TunnelSlot>,
    /// Until when to assume a refusal, and on which network.
    refused: Mutex<Option<(Instant, Network)>>,
}

impl Questions {
    fn is_refused(&self) -> bool {
        let refused = *self.refused.lock().unwrap();
        refused.is_some_and(|(until, place)| until > Instant::now() && place == network())
    }

    async fn answer(&self, question: Request) -> Result<Response> {
        let tunnel = self.tunnel.lock().unwrap().clone();
        let mut trouble = None;
        if let Some(tunnel) = &tunnel
            && self.is_refused()
        {
            match tunnel.ask(&question).await {
                Ok(answer) => return Ok(answer),
                Err(e) => trouble = Some(e),
            }
        }
        // Without a connection, the tunnel has none either.
        let answer = self.http.execute(copy(&question)).await?;
        if refusal(answer.status(), answer.headers()).is_none() {
            *self.refused.lock().unwrap() = None;
            return Ok(answer);
        }
        if let Some(trouble) = trouble {
            return Err(trouble);
        }
        let Some(tunnel) = tunnel else {
            return Ok(answer);
        };
        let answer = tunnel.ask(&question).await?;
        log::info!("YouTube refuses to answer this address, but not the tunnel");
        *self.refused.lock().unwrap() = Some((Instant::now() + DETOUR_MEMORY, network()));
        Ok(answer)
    }
}

impl Web for Questions {
    fn ask(&self, question: Request) -> BoxFuture<'_, Result<Response>> {
        Box::pin(self.answer(question))
    }
}

/// The song itself is unavailable, so no route leads to it.
fn is_final(error: &AudioUnavailable) -> bool {
    use AudioUnavailable::{LoginRequired, NoAudio, Refused};
    matches!(error, LoginRequired | NoAudio | Refused(_))
}

/// Radio and playback can request a catalog match at the same time.
/// Share their in-flight search and cache only successful results.
/// Streams are keyed by recording, including for directly recommended IDs.
pub struct YouTubeSource {
    yt: Innertube,
    http3: Innertube,
    tunnel: Arc<TunnelSlot>,
    video_cache: Mutex<HashMap<u64, Arc<OnceCell<String>>>>,
    url_cache: Mutex<HashMap<String, Arc<AudioStream>>>,
    /// The route that worked while a simpler one was refused. Prefer it until then.
    detour: Mutex<Option<(Route, Instant)>>,
    /// Do not ask from this address again before then.
    rate_limit: Mutex<Option<Instant>>,
    /// Where all of these come from.
    network: Mutex<Network>,
}

impl YouTubeSource {
    pub fn new(http: reqwest::Client) -> Result<Self> {
        let tunnel = Arc::<TunnelSlot>::default();
        let questions = Questions {
            http: http.clone(),
            tunnel: Arc::clone(&tunnel),
            refused: Mutex::default(),
        };
        Ok(Self {
            yt: Innertube::new(http.clone()).asking(Box::new(questions)),
            http3: Innertube::over_http3(http)?,
            tunnel,
            video_cache: Mutex::default(),
            url_cache: Mutex::default(),
            detour: Mutex::default(),
            rate_limit: Mutex::default(),
            network: Mutex::new(network()),
        })
    }

    /// For what YouTube knows about music, wherever it answers.
    pub fn innertube(&self) -> &Innertube {
        &self.yt
    }

    /// Choose the route for networks that YouTube refuses. Turning it off
    /// closes the tunnel, so forget the streams that depend on it.
    pub fn set_tunnel(&self, profile: Option<Profile>) {
        let route = profile.map(|profile| Arc::new(TunnelRoute::new(profile)));
        *self.tunnel.lock().unwrap() = route;
        self.url_cache.lock().unwrap().clear();
    }

    /// YouTube refuses, limits and signs links for an address. On another
    /// network, nothing of it holds any longer.
    fn follow_network(&self, network: Network) {
        let mut last = self.network.lock().unwrap();
        // Without a connection, it may still be the same one afterwards.
        if network == *last || network == Network::default() {
            return;
        }
        *last = network;
        log::info!("on another network, YouTube has to be asked again");
        *self.detour.lock().unwrap() = None;
        *self.rate_limit.lock().unwrap() = None;
        self.url_cache.lock().unwrap().clear();
    }

    pub fn can_resolve(&self, track: &SavedTrack) -> bool {
        track.youtube_id.is_some()
            || (!track.title.trim().is_empty() && !track.artist.trim().is_empty())
    }

    /// An exact video from the recommendation queue always takes precedence.
    /// Both the radio seed and the stream use this same recording.
    pub async fn match_video(&self, track: &SavedTrack) -> Result<String> {
        if let Some(id) = track.youtube_id.as_deref() {
            anyhow::ensure!(!id.trim().is_empty(), "empty YouTube video id");
            return Ok(id.to_owned());
        }
        if !self.can_resolve(track) {
            bail!("no matching recording for '{}'", track.title);
        }
        let slot = Arc::clone(
            self.video_cache
                .lock()
                .unwrap()
                .entry(track.id)
                .or_default(),
        );
        slot.get_or_try_init(|| {
            self.yt
                .match_track(&track.artist, &track.title, track.duration)
        })
        .await
        .cloned()
    }

    /// Return only a full stream. A player restriction propagates to the caller.
    pub async fn resolve_stream(&self, track: &SavedTrack) -> Result<Arc<AudioStream>> {
        let video_id = self.match_video(track).await?;
        self.follow_network(network());
        // A signed URL cached before a long pause may have expired. Drop it
        // before matching a new play request, leaving service checks intact.
        {
            let mut cache = self.url_cache.lock().unwrap();
            if let Some(stream) = cache.get(&video_id) {
                if stream_is_current(&stream.url, SystemTime::now()) {
                    return Ok(Arc::clone(stream));
                }
                cache.remove(&video_id);
            }
        }
        self.request_stream(&video_id).await
    }

    /// Every route, starting with the last detour for as long as it is fresh.
    fn routes(&self) -> Vec<Route> {
        let mut routes = vec![Route::Direct, Route::Http3, Route::Tunnel];
        if let Some((detour, until)) = *self.detour.lock().unwrap()
            && until > Instant::now()
        {
            routes.sort_by_key(|route| *route != detour);
        }
        routes
    }

    /// Go around a refusal, and remember how for the next songs.
    async fn request_stream(&self, video_id: &str) -> Result<Arc<AudioStream>> {
        let mut refusal = None;
        for route in self.routes() {
            let result = match route {
                Route::Direct => self.ask_from_here(&self.yt, video_id).await,
                Route::Http3 => self.ask_from_here(&self.http3, video_id).await,
                Route::Tunnel => {
                    let tunnel = self.tunnel.lock().unwrap().clone();
                    let Some(tunnel) = tunnel else { continue };
                    tunnel.audio_stream(video_id).await
                }
            };
            let error = match result {
                Ok(stream) => {
                    if refusal.is_some() {
                        log::info!("YouTube answers over {route:?}");
                        *self.detour.lock().unwrap() =
                            Some((route, Instant::now() + DETOUR_MEMORY));
                    }
                    let stream = Arc::new(stream);
                    self.url_cache
                        .lock()
                        .unwrap()
                        .insert(video_id.to_owned(), Arc::clone(&stream));
                    return Ok(stream);
                }
                Err(e) => e,
            };
            match error.downcast_ref() {
                Some(reason) if is_final(reason) => return Err(error),
                Some(_) => refusal = Some(error),
                // No connection at all, which the other routes need as well.
                None if route == Route::Direct => {
                    let refusal = refusal.filter(|e| e.is::<AudioUnavailable>());
                    return Err(refusal.unwrap_or(error));
                }
                None => {
                    log::info!("{route:?}: {error:#}");
                    refusal.get_or_insert(error);
                }
            }
        }
        Err(refusal.unwrap_or_else(|| anyhow!("no route to YouTube")))
    }

    /// A rate limit applies to every song requested from this address.
    async fn ask_from_here(&self, yt: &Innertube, video_id: &str) -> Result<AudioStream> {
        let now = Instant::now();
        if let Some(until) = self.rate_limit.lock().unwrap().filter(|until| *until > now) {
            return Err(AudioUnavailable::RateLimited(until - now).into());
        }
        let result = yt.audio_stream(video_id).await;
        if let Err(e) = &result
            && let Some(AudioUnavailable::RateLimited(delay)) = e.downcast_ref()
        {
            *self.rate_limit.lock().unwrap() = Some(now + *delay);
        }
        result
    }

    /// Replace a stream that keeps failing. If the CDN refused it, either its
    /// signature expired or YouTube no longer trusts its session.
    async fn renew(&self, stream: Arc<AudioStream>, refused: bool) -> Result<Arc<AudioStream>> {
        self.follow_network(network());
        if refused {
            self.yt.distrust(&stream);
            self.http3.distrust(&stream);
            let tunnel = self.tunnel.lock().unwrap().clone();
            if let Some(open) = tunnel.as_ref().and_then(|tunnel| tunnel.open.get()) {
                open.yt.distrust(&stream);
            }
        }
        self.url_cache.lock().unwrap().remove(&stream.video_id);
        self.request_stream(&stream.video_id).await
    }

    /// Transfer a stream into `out`, surviving interruptions and network
    /// changes. A playback buffer decides what it needs next. Any other buffer
    /// receives the whole file as fast as possible.
    pub async fn fetch(&self, stream: Arc<AudioStream>, out: &GrowingBuffer) -> Result<()> {
        transfer(stream, out, |stale, refused| self.renew(stale, refused)).await
    }

    /// Save a stream while it arrives. A long recording may not fit in memory.
    pub(crate) async fn download(&self, stream: Arc<AudioStream>, path: &Path) -> Result<()> {
        let file = tokio::fs::File::create(path).await?;
        save(stream, file, |stale, refused| self.renew(stale, refused)).await
    }
}

// -------------------------------------------------------------------------
// Growing buffer. Keep the original HTTP allocations so a seek can
// revisit earlier audio without copying each range into a second buffer.
// -------------------------------------------------------------------------

/// How far playback is ahead of the listener.
const READ_AHEAD: Duration = Duration::from_secs(30);
/// How much to ask for at once. Little is wasted when the listener skips the
/// song.
const PLAY_RANGE: Duration = Duration::from_secs(15);
/// After running dry, collect this much before going on, instead of stuttering
/// at every packet that arrives.
const REFILL: Duration = Duration::from_secs(4);
/// How much of a stream to keep, which is about an hour. A recording can be
/// longer: what is furthest from the listener makes room, and arrives again if
/// they return to it.
const MEMORY: u64 = 64 << 20;
/// Reopening a demuxer visits the header before its real destination. Do not
/// take that visit for the new playback position.
const SETTLE: Duration = Duration::from_millis(150);

struct BufferInner {
    /// By offset, never overlapping. A forward seek leaves a gap behind.
    chunks: BTreeMap<u64, Bytes>,
    /// Total size of the chunks, or of the file.
    len: u64,
    sealed: bool,
    /// If the fetcher hit a hard error before completing, it lands here
    /// and anyone waiting on `wait_until_ready` surfaces it. Readers that
    /// are already consuming the buffer just see an early EOF.
    error: Option<String>,
    /// Total stream size announced up-front by the resolver (typically
    /// `adaptiveFormats.contentLength`). Reported through
    /// `MediaSource::byte_len` so symphonia's MKV demuxer knows the
    /// stream is seekable even while it's still being downloaded.
    /// `None` for sources with no reliable size estimate.
    expected_size: Option<u64>,
    /// How many bytes a second of audio takes. Only live playback follows its
    /// reader. Everything else can finish independently of a decoder.
    pace: Option<u64>,
    /// The newest reader. Older ones belong to a position the listener left.
    reader: u64,
    position: u64,
    /// The newest reader cannot continue without the bytes at `position`.
    waiting: bool,
}

impl BufferInner {
    /// The bytes that play for this long.
    fn size(&self, time: Duration) -> u64 {
        self.pace.unwrap_or_default() * time.as_secs()
    }

    /// End of the bytes available without interruption from `position`.
    fn available_to(&self, position: u64) -> u64 {
        let current = self.chunks.range(..=position).next_back();
        let mut end = position;
        for (&start, bytes) in current
            .into_iter()
            .chain(self.chunks.range(position.saturating_add(1)..))
        {
            if start > end {
                break;
            }
            end = end.max(start + bytes.len() as u64);
        }
        end
    }

    /// The first missing range that playback will need soon.
    fn next_gap(&self, total: u64) -> Option<Range<u64>> {
        let start = self.available_to(self.position);
        if start >= total || start >= self.position + self.size(READ_AHEAD) {
            return None;
        }
        let next = self.chunks.range(start..).next();
        let end = next.map_or(total, |(&next, _)| next);
        Some(start..end.min(start + self.size(PLAY_RANGE)))
    }

    /// Forget what is furthest from the listener. The beginning stays, because
    /// every jump looks up its destination there.
    fn make_room(&mut self) {
        while self.len > MEMORY {
            let mut rest = self.chunks.range(self.size(PLAY_RANGE)..);
            let ends = [rest.next(), rest.next_back()].into_iter().flatten();
            let furthest = ends.max_by_key(|(start, _)| start.abs_diff(self.position));
            let Some((&start, bytes)) = furthest else {
                return;
            };
            self.len -= bytes.len() as u64;
            self.chunks.remove(&start);
        }
    }
}

/// The audio that all writers and readers of a buffer share.
struct Recording {
    inner: Mutex<BufferInner>,
    /// Local audio is read from there, and has no chunks. The disk can take its
    /// time, so this has a lock of its own.
    file: Option<Mutex<File>>,
    /// Bytes arrived, or none will any more.
    grown: Condvar,
    /// The newest reader is somewhere else, or cannot continue.
    moved: Notify,
}

impl Recording {
    fn lock(&self) -> MutexGuard<'_, BufferInner> {
        self.inner.lock().unwrap()
    }

    fn fail(&self, error: String) {
        let mut g = self.lock();
        g.sealed = true;
        g.error = Some(error);
        drop(g);
        self.grown.notify_all();
    }
}

/// Writer side. Held by the network fetch task; cloneable so the task can
/// pass it to helpers. A clone is another handle to the same audio.
#[derive(Clone)]
pub struct GrowingBuffer {
    audio: Arc<Recording>,
}

impl Default for GrowingBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl GrowingBuffer {
    /// How many buffers and readers share this audio.
    #[cfg(test)]
    pub(crate) fn owners(&self) -> usize {
        Arc::strong_count(&self.audio)
    }

    pub fn new() -> Self {
        Self::with_capacity(0)
    }

    /// Announce the final length to the demuxer, without reserving any
    /// memory for the (possibly untrusted) stream length.
    pub fn with_capacity(cap: usize) -> Self {
        Self::with(cap, None)
    }

    fn with(cap: usize, file: Option<File>) -> Self {
        let inner = BufferInner {
            chunks: BTreeMap::new(),
            len: 0,
            sealed: false,
            error: None,
            expected_size: (cap > 0).then_some(cap as u64),
            pace: None,
            reader: 0,
            position: 0,
            waiting: true,
        };
        let audio = Recording {
            inner: Mutex::new(inner),
            file: file.map(Mutex::new),
            grown: Condvar::new(),
            moved: Notify::new(),
        };
        Self {
            audio: Arc::new(audio),
        }
    }

    /// For a stream that is played while it arrives.
    pub(crate) fn for_playback(cap: usize, bitrate: u64) -> Self {
        let buf = Self::with_capacity(cap);
        // Not less than this, in case that the stream does not tell.
        buf.lock().pace = Some(bitrate.max(64_000) / 8);
        buf
    }

    /// Local audio, which is read while it plays.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        let buf = Self::with(len as usize, Some(file));
        let mut g = buf.lock();
        (g.len, g.sealed) = (len, true);
        drop(g);
        Ok(buf)
    }

    fn lock(&self) -> MutexGuard<'_, BufferInner> {
        self.audio.lock()
    }

    /// Wait until playback needs more audio. `None` once nothing is missing.
    async fn next_gap(&self) -> Option<Range<u64>> {
        loop {
            let (gap, waiting) = {
                let g = self.lock();
                let total = g.expected_size.filter(|&total| g.len < total)?;
                (g.next_gap(total), g.waiting)
            };
            let moved = self.audio.moved.notified();
            match gap {
                Some(gap) if waiting => return Some(gap),
                Some(gap) => {
                    if timeout(SETTLE, moved).await.is_err() {
                        return Some(gap);
                    }
                }
                None => moved.await,
            }
        }
    }

    /// Completes when the reader cannot continue and `gap` would not help it.
    async fn needs_other_than(&self, gap: &Range<u64>) {
        loop {
            {
                let g = self.lock();
                if g.waiting && !gap.contains(&g.available_to(g.position)) {
                    return;
                }
            }
            // notify_one stores a permit even when a read raced the await.
            self.audio.moved.notified().await;
        }
    }

    pub fn append(&self, data: &[u8]) {
        self.append_bytes(Bytes::copy_from_slice(data));
    }

    /// Continue a buffer that is only ever filled from start to end.
    pub fn append_bytes(&self, bytes: Bytes) {
        let start = self.lock().len;
        self.insert(start, bytes);
    }

    /// Store bytes that were missing so far.
    pub(crate) fn insert(&self, start: u64, bytes: Bytes) {
        if bytes.is_empty() {
            return;
        }
        let mut g = self.lock();
        g.len += bytes.len() as u64;
        g.chunks.insert(start, bytes);
        if g.pace.is_some() {
            g.make_room();
        }
        drop(g);
        self.audio.grown.notify_all();
    }

    /// Mark the buffer complete. Any subsequent `read` past the current
    /// length returns `Ok(0)` (EOF) instead of waiting.
    pub fn seal(&self) {
        self.lock().sealed = true;
        self.audio.grown.notify_all();
    }

    /// Mark the buffer failed and sealed.
    pub fn fail(&self, msg: impl Into<String>) {
        self.audio.fail(msg.into());
    }

    /// Check after the decoder drains, outside the real-time callback.
    /// A failed transfer must never advance the queue as a natural EOF.
    pub(crate) fn failed(&self) -> bool {
        self.lock().error.is_some()
    }

    /// Bytes received so far (lock briefly).
    pub fn len(&self) -> usize {
        self.lock().len as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Create a new reader pointing at offset 0. Each reader tracks its own
    /// position, but only the newest one may wait for missing audio. This
    /// releases a decoder blocked at a position that a seek just abandoned.
    pub fn reader(&self) -> GrowingReader {
        let mut g = self.lock();
        g.reader += 1;
        g.waiting = false;
        let id = g.reader;
        drop(g);
        self.audio.grown.notify_all();
        GrowingReader {
            audio: Arc::clone(&self.audio),
            id,
            origin: 0,
            pos: 0,
        }
    }

    /// Block the calling thread until there is enough to start playing. A
    /// buffer that does not follow its reader has to be complete. Returns
    /// `Err` if the fetcher failed before.
    pub fn wait_until_ready(&self) -> Result<()> {
        let mut g = self.lock();
        let total = g.expected_size.unwrap_or(u64::MAX);
        let needed = g.pace.map_or(total, |_| total.min(g.size(REFILL)));
        loop {
            if let Some(err) = &g.error {
                return Err(anyhow!("stream failed: {err}"));
            }
            if g.sealed || g.available_to(0) >= needed {
                return Ok(());
            }
            g = self.audio.grown.wait(g).unwrap();
        }
    }

    /// Seed the buffer with a complete chunk and seal it immediately, for
    /// sources that already have all the bytes.
    pub fn from_vec(data: Vec<u8>) -> Self {
        let buf = Self::with_capacity(data.len());
        buf.append_bytes(data.into());
        buf.seal();
        buf
    }
}

/// Reader side. `Read + Seek + Send + Sync + 'static`, which is what
/// `rodio::Decoder::try_from<R>` requires. A clone belongs to the same
/// playback position and does not replace the original.
#[derive(Clone)]
pub struct GrowingReader {
    audio: Arc<Recording>,
    id: u64,
    origin: u64,
    pos: u64,
}

impl GrowingReader {
    /// Make the already-consumed header invisible to both seek and length.
    pub(crate) fn start_here(&mut self) {
        self.origin = self.pos;
    }
}

fn read_file(file: &Mutex<File>, position: u64, buf: &mut [u8]) -> io::Result<usize> {
    let mut file = file.lock().unwrap();
    file.seek(SeekFrom::Start(position))?;
    file.read(buf)
}

impl Read for GrowingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let audio = &*self.audio;
        if let Some(file) = &audio.file {
            let read = read_file(file, self.pos, buf);
            match &read {
                Ok(n) => self.pos += *n as u64,
                // The decoder stops here, but this is not the end of the song.
                Err(e) => audio.fail(format!("read the audio file: {e}")),
            }
            return read;
        }
        let mut g = audio.lock();
        let mut needed = 1;
        loop {
            let end = g.available_to(self.pos);
            let complete = g.sealed || g.expected_size.is_some_and(|total| end >= total);
            if end > self.pos && (complete || end - self.pos >= needed) {
                let (start, bytes) = g.chunks.range(..=self.pos).next_back().unwrap();
                let available = &bytes[(self.pos - start) as usize..];
                let n = buf.len().min(available.len());
                buf[..n].copy_from_slice(&available[..n]);
                self.pos += n as u64;
                if g.reader == self.id {
                    g.position = self.pos;
                    g.waiting = false;
                    audio.moved.notify_one();
                }
                return Ok(n);
            }
            if complete {
                // The decoder drains either way. The transport checks
                // GrowingBuffer::failed before treating this as a natural EOF.
                return Ok(0);
            }
            if g.reader != self.id {
                return Err(io::Error::other("playback moved to another position"));
            }
            // The reader must express demand before blocking or both sides
            // could wait.
            g.position = self.pos;
            g.waiting = true;
            audio.moved.notify_one();
            needed = g.size(REFILL);
            g = audio.grown.wait(g).unwrap();
        }
    }
}

impl Seek for GrowingReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let absolute = match pos {
            SeekFrom::Start(p) => self.origin.checked_add(p),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => {
                let g = self.audio.lock();
                g.expected_size.unwrap_or(g.len).checked_add_signed(d)
            }
        };
        self.pos = absolute.filter(|&p| p >= self.origin).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "seek outside audio source")
        })?;
        Ok(self.pos - self.origin)
    }
}

/// `symphonia` wraps the reader in a `MediaSourceStream` that requires
/// this trait. We always claim seekability because `GrowingReader`'s
/// `Seek` impl always succeeds, and a read of bytes that haven't arrived
/// yet makes the fetcher get them next.
///
/// `byte_len` reports the stream's *final* total when the resolver
/// gave us one up front (via `GrowingBuffer::with_capacity`), which
/// is what `symphonia-format-mkv` needs to open the container — its
/// `try_new` path refuses to proceed when a seekable source has no
/// known length. If no size is known we fall back to the current
/// buffered length so symphonia at least sees something.
impl symphonia::core::io::MediaSource for GrowingReader {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        let g = self.audio.lock();
        g.expected_size
            .or_else(|| {
                // Fallback: if the stream is fully downloaded we know the
                // exact size; otherwise `None` signals "unknown but growing".
                g.sealed.then_some(g.len)
            })
            .and_then(|len| len.checked_sub(self.origin))
    }
}

// -------------------------------------------------------------------------
// Fetcher. Moves a remote file into a `GrowingBuffer` or to the disk.
// -------------------------------------------------------------------------

const DOWNLOAD_RANGE: u64 = 512 * 1024;
/// Modest pool: enough to overlap network latency but not so wide
/// that YouTube's CDN starts throttling (empirically around 24).
const PARALLEL: usize = 8;
/// The network is considered stuck after this long without a single byte.
const STALL: Duration = Duration::from_secs(10);
/// Keep trying through a tunnel, a lift or a switch from Wi-Fi to mobile data.
const PATIENCE: Duration = Duration::from_secs(120);
/// Each one asks YouTube for another URL.
const MAX_REFUSALS: u32 = 3;

enum RangeError {
    /// The CDN will not serve this URL again.
    Refused(StatusCode),
    /// The same request may work later.
    Interrupted(anyhow::Error),
    /// The disk is full, or gone.
    Unsaved(io::Error),
}

impl From<anyhow::Error> for RangeError {
    fn from(error: anyhow::Error) -> Self {
        Self::Interrupted(error)
    }
}

/// Where the bytes go that arrive.
enum Target<'a> {
    Buffer(&'a GrowingBuffer),
    /// Several ranges take turns, each at its own place.
    File(tokio::sync::Mutex<tokio::fs::File>),
}

impl Target<'_> {
    async fn store(&self, start: u64, bytes: Bytes) -> io::Result<()> {
        match self {
            Self::Buffer(buffer) => buffer.insert(start, bytes),
            Self::File(file) => {
                let mut file = file.lock().await;
                file.seek(SeekFrom::Start(start)).await?;
                file.write_all(&bytes).await?;
            }
        }
        Ok(())
    }
}

/// Fill a buffer. One for playback decides what it needs next.
async fn transfer<F: Future<Output = Result<Arc<AudioStream>>>>(
    stream: Arc<AudioStream>,
    buffer: &GrowingBuffer,
    renew: impl Fn(Arc<AudioStream>, bool) -> F,
) -> Result<()> {
    let transfer = Transfer::new(stream, renew);
    let paced = buffer.lock().pace.is_some();
    let result = if paced {
        transfer.follow(buffer).await
    } else {
        transfer.fetch_all(&Target::Buffer(buffer)).await
    };
    // Even a refused stream must wake prebuffer/decoder waiters.
    match &result {
        Ok(()) => buffer.seal(),
        Err(e) => buffer.fail(format!("{e:#}")),
    }
    result
}

async fn save<F: Future<Output = Result<Arc<AudioStream>>>>(
    stream: Arc<AudioStream>,
    file: tokio::fs::File,
    renew: impl Fn(Arc<AudioStream>, bool) -> F,
) -> Result<()> {
    let target = Target::File(file.into());
    Transfer::new(stream, renew).fetch_all(&target).await?;
    if let Target::File(file) = target {
        // The last write may still be on its way.
        file.into_inner().flush().await?;
    }
    Ok(())
}

/// One remote file, possibly over several signed URLs.
struct Transfer<R> {
    stream: Mutex<Arc<AudioStream>>,
    renewal: tokio::sync::Mutex<()>,
    renew: R,
}

impl<R, F> Transfer<R>
where
    R: Fn(Arc<AudioStream>, bool) -> F,
    F: Future<Output = Result<Arc<AudioStream>>>,
{
    fn new(stream: Arc<AudioStream>, renew: R) -> Self {
        Self {
            stream: Mutex::new(stream),
            renewal: tokio::sync::Mutex::new(()),
            renew,
        }
    }

    /// Fetch what the listener needs next, until nothing is missing.
    async fn follow(&self, buffer: &GrowingBuffer) -> Result<()> {
        let out = Target::Buffer(buffer);
        while let Some(gap) = buffer.next_gap().await {
            tokio::select! {
                result = self.fill(gap.clone(), &out) => result?,
                // A seek went elsewhere. Keep what arrived and follow it.
                () = buffer.needs_other_than(&gap) => {}
            }
        }
        Ok(())
    }

    /// Fetch the whole file as fast as possible.
    async fn fetch_all(&self, out: &Target<'_>) -> Result<()> {
        use futures::stream::{StreamExt, TryStreamExt};
        let total = self.stream.lock().unwrap().content_length;
        futures::stream::iter((0..total).step_by(DOWNLOAD_RANGE as usize))
            .map(|start| self.fill(start..total.min(start + DOWNLOAD_RANGE), out))
            .buffer_unordered(PARALLEL)
            .try_collect()
            .await
    }

    /// Fetch a range that is missing from `out`, however many requests it takes.
    async fn fill(&self, mut range: Range<u64>, out: &Target<'_>) -> Result<()> {
        let mut progress = Instant::now();
        let (mut failures, mut refusals) = (0, 0);
        loop {
            let stream = Arc::clone(&self.stream.lock().unwrap());
            let start = range.start;
            let error = match fetch_range(&stream, &mut range, out).await {
                Ok(()) => return Ok(()),
                Err(e) => e,
            };
            if range.start > start {
                progress = Instant::now();
                (failures, refusals) = (0, 0);
            }
            failures += 1;
            let refused = match error {
                RangeError::Refused(status) => {
                    log::info!("audio at byte {start} refused: HTTP {status}");
                    refusals += 1;
                    anyhow::ensure!(refusals <= MAX_REFUSALS, "audio refused: HTTP {status}");
                    true
                }
                RangeError::Interrupted(e) => {
                    log::info!("audio at byte {} interrupted: {e:#}", range.start);
                    if progress.elapsed() > PATIENCE {
                        return Err(e);
                    }
                    false
                }
                RangeError::Unsaved(e) => return Err(e).context("save audio"),
            };
            // Another URL can also lead around a broken server or route.
            if refused || failures % 3 == 0 {
                match self.replace(stream, refused).await {
                    Ok(()) if refused && refusals == 1 => continue,
                    Ok(()) => {}
                    // YouTube answered, and the answer will not change soon.
                    Err(e) if e.is::<AudioUnavailable>() => return Err(e),
                    Err(e) => log::info!("renew audio stream: {e:#}"),
                }
            }
            let delay = Duration::from_millis(250 << (failures - 1).min(4));
            tokio::time::sleep(delay).await;
        }
    }

    /// Parallel ranges can all fail at once. One renewal serves them all.
    async fn replace(&self, stale: Arc<AudioStream>, refused: bool) -> Result<()> {
        let _renewal = self.renewal.lock().await;
        if self.stream.lock().unwrap().url != stale.url {
            return Ok(());
        }
        let fresh = (self.renew)(Arc::clone(&stale), refused).await?;
        if (fresh.content_length, &fresh.mime) != (stale.content_length, &stale.mime) {
            return Err(AudioUnavailable::Refused("the audio file changed".into()).into());
        }
        *self.stream.lock().unwrap() = fresh;
        Ok(())
    }
}

/// Issue one HTTP Range request. Store bytes as they arrive and advance
/// `range`, so that neither playback nor a retry has to wait for all of it.
async fn fetch_range(
    stream: &AudioStream,
    range: &mut Range<u64>,
    out: &Target<'_>,
) -> Result<(), RangeError> {
    let request = stream.http.get(&stream.url).header(
        header::RANGE,
        format!("bytes={}-{}", range.start, range.end - 1),
    );
    let mut response = timeout(STALL, request.send())
        .await
        .context("no response")?
        .map_err(|e| anyhow!(e.without_url()))?;
    let status = response.status();
    if status.is_client_error() && status != StatusCode::TOO_MANY_REQUESTS {
        return Err(RangeError::Refused(status));
    }
    // Some HTTP/2 stacks fulfill the Range with a 200 instead of a 206 but
    // hand back only the requested slice.
    let partial = status == StatusCode::PARTIAL_CONTENT
        || (status == StatusCode::OK && response.content_length() == Some(range.end - range.start));
    if !partial {
        return Err(anyhow!("HTTP {status}").into());
    }
    while !range.is_empty() {
        let mut chunk = timeout(STALL, response.chunk())
            .await
            .context("stalled")?
            .map_err(|e| anyhow!(e.without_url()))?
            .context("response ended early")?;
        chunk.truncate((range.end - range.start) as usize);
        let start = range.start;
        range.start += chunk.len() as u64;
        out.store(start, chunk).await.map_err(RangeError::Unsaved)?;
    }
    Ok(())
}

#[cfg(test)]
fn test_stream(url: String, content_length: u64) -> Arc<AudioStream> {
    Arc::new(AudioStream {
        url,
        content_length,
        bitrate: 128_000,
        mime: "audio/webm".into(),
        video_id: "video".into(),
        http: crate::http::client().unwrap(),
        session: None,
    })
}

#[cfg(test)]
mod resolution_tests {
    use super::*;
    use crate::models::DzTrack;

    #[test]
    fn cache_drops_expired_streams_after_long_pauses() {
        let now = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1000);
        assert!(!stream_is_current(
            "https://example.org/audio?expire=999",
            now
        ));
        assert!(!stream_is_current(
            "https://example.org/audio?expire=1015",
            now
        ));
        assert!(stream_is_current(
            "https://example.org/audio?expire=1600",
            now
        ));
        assert!(stream_is_current("https://example.org/audio", now));
    }

    fn youtube() -> YouTubeSource {
        YouTubeSource::new(crate::http::client().unwrap()).unwrap()
    }

    #[test]
    fn a_detour_is_preferred_only_while_fresh() {
        let yt = youtube();
        let usual = [Route::Direct, Route::Http3, Route::Tunnel];
        assert_eq!(yt.routes(), usual);
        *yt.detour.lock().unwrap() = Some((Route::Tunnel, Instant::now() + DETOUR_MEMORY));
        assert_eq!(yt.routes(), [Route::Tunnel, Route::Direct, Route::Http3]);
        *yt.detour.lock().unwrap() = Some((Route::Tunnel, Instant::now()));
        assert_eq!(yt.routes(), usual);
    }

    #[test]
    fn a_refusal_only_counts_on_its_network() {
        let yt = youtube();
        let [wifi, mobile] =
            ["192.168.0.7", "10.20.0.3"].map(|address| [address.parse().ok(), None]);
        yt.follow_network(wifi);
        let later = Instant::now() + DETOUR_MEMORY;
        *yt.detour.lock().unwrap() = Some((Route::Http3, later));
        *yt.rate_limit.lock().unwrap() = Some(later);
        let stream = test_stream("https://example.org/audio".into(), 1);
        yt.url_cache.lock().unwrap().insert("video".into(), stream);
        for network in [wifi, Network::default(), wifi] {
            yt.follow_network(network);
            assert_eq!(yt.routes()[0], Route::Http3);
            assert_eq!(*yt.rate_limit.lock().unwrap(), Some(later));
            assert_eq!(yt.url_cache.lock().unwrap().len(), 1);
        }
        yt.follow_network(mobile);
        assert_eq!(yt.routes()[0], Route::Direct);
        assert_eq!(*yt.rate_limit.lock().unwrap(), None);
        assert!(yt.url_cache.lock().unwrap().is_empty());
    }

    /// A tunnel to a peer that never answers.
    fn silent_tunnel() -> TunnelRoute {
        let key = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let profile = serde_json::json!({
            "private_key": key, "peer_key": key,
            "addresses": ["10.0.0.2"], "endpoints": ["127.0.0.1:9"],
        });
        TunnelRoute::new(serde_json::from_value(profile).unwrap())
    }

    #[tokio::test]
    async fn the_tunnel_asks_what_this_address_is_not_told() {
        use std::sync::atomic::{AtomicU16, Ordering::Relaxed};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        // What each of them gets, and who asked.
        let [here, there] = [403, 200].map(|status| Arc::new(AtomicU16::new(status)));
        let asked = Arc::new(Mutex::new(String::new()));
        let (statuses, log) = ([&here, &there].map(Arc::clone), Arc::clone(&asked));
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = server.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"question") {
                    assert_ne!(socket.read_buf(&mut request).await.unwrap(), 0);
                }
                let request = String::from_utf8(request).unwrap();
                let by_tunnel = request.contains("user-agent: tunnel");
                *log.lock().unwrap() += if by_tunnel { "T" } else { "H" };
                let status = statuses[usize::from(by_tunnel)].load(Relaxed);
                let answer = format!("HTTP/1.1 {status} \r\ncontent-length: 0\r\n\r\n");
                socket.write_all(answer.as_bytes()).await.unwrap();
            }
        });
        let client = |name: &str| {
            let builder = crate::http::builder().unwrap().pool_max_idle_per_host(0);
            builder.user_agent(name).build().unwrap()
        };
        let questions = Questions {
            http: client("here"),
            tunnel: Arc::default(),
            refused: Mutex::default(),
        };
        let ask = async || {
            let question = questions.http.post(&url).body("question");
            let answer = questions.ask(question.build().unwrap()).await;
            let answer = answer.map(|answer| answer.status().as_u16());
            (answer, std::mem::take(&mut *asked.lock().unwrap()))
        };
        let told = async |status: u16, by: &str| {
            let (answer, asked) = ask().await;
            assert_eq!((answer.unwrap(), &*asked), (status, by));
        };
        // Without a tunnel, this is all there is to say.
        told(403, "H").await;
        told(403, "H").await;
        let tunnel = TunnelRoute {
            open: OnceCell::from(OpenTunnel {
                http: client("tunnel"),
                yt: Innertube::new(client("tunnel")),
                _tunnel: Tunnel::to_nowhere(),
            }),
            ..silent_tunnel()
        };
        *questions.tunnel.lock().unwrap() = Some(Arc::new(tunnel));
        told(200, "HT").await;
        told(200, "T").await;
        // Another network may be welcome.
        questions.refused.lock().unwrap().as_mut().unwrap().1 = Network::default();
        told(200, "HT").await;
        // The tunnel can get refused as well.
        there.store(429, Relaxed);
        for by in ["TH", "TH"] {
            let (answer, asked) = ask().await;
            let error = answer.unwrap_err();
            let reason = error.downcast_ref();
            assert!(matches!(reason, Some(AudioUnavailable::RateLimited(_))));
            assert_eq!(asked, by);
        }
        here.store(200, Relaxed);
        told(200, "TH").await;
        // From now on, there is no reason for a detour.
        there.store(200, Relaxed);
        told(200, "H").await;
        // Nor is there one for a question that has no answer.
        here.store(404, Relaxed);
        told(404, "H").await;
        assert_eq!(*questions.refused.lock().unwrap(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn nobody_waits_twice_for_a_tunnel_that_does_not_connect() {
        let tunnel = silent_tunnel();
        let start = tokio::time::Instant::now();
        let once = async {
            let error = tunnel.open().await.err().unwrap();
            let reason = error.downcast_ref();
            assert!(matches!(reason, Some(AudioUnavailable::TunnelDown)));
            start.elapsed()
        };
        let took = once.await;
        assert!(!took.is_zero());
        let start = tokio::time::Instant::now();
        // All parts of a search ask at the same time.
        let all = (0..7).map(|_| tunnel.open());
        let all = futures::future::join_all(all).await;
        assert!(all.iter().all(Result::is_err));
        assert_eq!(start.elapsed(), took);
    }

    #[tokio::test]
    async fn a_rate_limit_covers_every_route_from_this_address() {
        let yt = youtube();
        let minute = Duration::from_secs(60);
        *yt.rate_limit.lock().unwrap() = Some(Instant::now() + minute);
        // Nothing listens for this request. It must not be sent at all.
        let error = yt.request_stream("video").await.unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(AudioUnavailable::RateLimited(left)) if *left <= minute
        ));
    }

    #[tokio::test]
    async fn old_catalog_preview_never_becomes_a_playable_url() {
        let legacy: DzTrack = serde_json::from_value(serde_json::json!({
            "id": 123, "title": "Unknown artist", "preview": "https://example.invalid/clip.mp3"
        }))
        .unwrap();
        let yt = youtube();
        assert!(yt.resolve_stream(&legacy.into()).await.is_err());
    }

    #[tokio::test]
    async fn direct_recommendation_beats_cached_match_and_uses_its_own_stream() {
        let yt = youtube();
        let mut track: SavedTrack = DzTrack {
            id: 42,
            ..Default::default()
        }
        .into();
        yt.video_cache
            .lock()
            .unwrap()
            .insert(42, Arc::new(OnceCell::from("recording_A".to_owned())));
        for id in ["recording_A", "recording_B"] {
            let url = format!("https://example.invalid/{id}");
            yt.url_cache
                .lock()
                .unwrap()
                .insert(id.into(), test_stream(url, 1000));
        }
        track.youtube_id = Some("recording_B".into());
        assert_eq!(yt.match_video(&track).await.unwrap(), "recording_B");
        assert_eq!(
            yt.resolve_stream(&track).await.unwrap().url,
            "https://example.invalid/recording_B"
        );
        track.youtube_id = Some("".into());
        assert!(yt.match_video(&track).await.is_err());
        // Streams may depend on a tunnel that is closed now.
        yt.set_tunnel(None);
        assert!(yt.url_cache.lock().unwrap().is_empty());
    }
}

#[cfg(test)]
mod buffer_tests {
    use super::*;
    use std::task::Poll;

    #[tokio::test(start_paused = true)]
    async fn playback_limits_read_ahead_and_follows_the_reader() {
        const RATE: u64 = 20_000;
        let [read_ahead, play_range, refill] =
            [READ_AHEAD, PLAY_RANGE, REFILL].map(|time| time.as_secs() * RATE);
        let total = 16 * read_ahead;
        let buffer = GrowingBuffer::for_playback(total as usize, RATE * 8);
        let fill = |gap: Range<u64>| {
            buffer.insert(
                gap.start,
                Bytes::from(vec![7; (gap.end - gap.start) as usize]),
            )
        };
        while let Poll::Ready(gap) = futures::poll!(Box::pin(buffer.next_gap())) {
            fill(gap.unwrap());
            if buffer.len() as u64 >= read_ahead {
                break;
            }
        }
        buffer.wait_until_ready().unwrap();
        {
            let idle = buffer.next_gap();
            tokio::pin!(idle);
            assert!(futures::poll!(&mut idle).is_pending(), "enough for now");
        }
        // Playing on makes room for more, but it is not urgent.
        let mut reader = buffer.reader();
        reader.read_exact(&mut vec![0; 4096]).unwrap();
        let ahead = buffer.next_gap().await.unwrap();
        assert_eq!(ahead, read_ahead..read_ahead + play_range);

        // A reader that jumps gets its destination and nothing in between.
        let far = 9 * read_ahead + 123;
        let waiting = std::thread::spawn(move || {
            reader.seek(SeekFrom::Start(far)).unwrap();
            let mut heard = vec![0; 1000];
            reader.read_exact(&mut heard).unwrap();
            heard
        });
        buffer.needs_other_than(&ahead).await;
        let gap = buffer.next_gap().await.unwrap();
        assert_eq!(gap, far..far + play_range);
        // A few bytes are not enough to continue without stuttering.
        fill(far..far + 5000);
        std::thread::sleep(Duration::from_millis(50));
        assert!(!waiting.is_finished());
        fill(far + 5000..far + refill);
        assert_eq!(waiting.join().unwrap(), vec![7; 1000]);
        assert_eq!(
            buffer.next_gap().await.unwrap(),
            far + refill..far + refill + play_range
        );
    }

    /// Ten hours, which are 576 MB.
    #[tokio::test(start_paused = true)]
    async fn a_long_recording_plays_to_the_end_in_little_memory() {
        const RATE: u64 = 16_000;
        const TOTAL: u64 = 36_000 * RATE;
        let buffer = GrowingBuffer::for_playback(TOTAL as usize, RATE * 8);
        let mut reader = buffer.reader();
        let bytes = Bytes::from(vec![7; (PLAY_RANGE.as_secs() * RATE) as usize]);
        let arrive = async || {
            let gap = buffer.next_gap().await.unwrap();
            let bytes = bytes.slice(..(gap.end - gap.start) as usize);
            buffer.insert(gap.start, bytes);
            assert!(buffer.len() as u64 <= MEMORY);
            gap
        };
        let mut heard = vec![0; bytes.len()];
        for _ in 0..TOTAL / bytes.len() as u64 {
            while buffer.lock().available_to(reader.pos) < reader.pos + heard.len() as u64 {
                arrive().await;
            }
            reader.read_exact(&mut heard).unwrap();
        }
        assert_eq!(reader.read(&mut heard).unwrap(), 0);
        assert!(buffer.len() as u64 > MEMORY - bytes.len() as u64);

        // The last hour is still here, and so is the beginning with its index.
        let mut reader = buffer.reader();
        for position in [0, TOTAL - MEMORY * 9 / 10, 0] {
            reader.seek(SeekFrom::Start(position)).unwrap();
            reader.read_exact(&mut [0; 1000]).unwrap();
        }
        // What came after it arrives again.
        let next = bytes.len() as u64;
        assert_eq!(arrive().await, next..2 * next);
    }

    #[test]
    fn a_local_file_is_read_where_it_is() {
        let path = std::env::temp_dir().join("sonzeira-local.bin");
        let bytes: Vec<u8> = (0..100_000u32).map(|i| (i / 7) as u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        let buffer = GrowingBuffer::open(&path).unwrap();
        buffer.wait_until_ready().unwrap();
        assert_eq!(buffer.len(), bytes.len());
        assert!(buffer.lock().chunks.is_empty());
        let mut heard = Vec::new();
        buffer.reader().read_to_end(&mut heard).unwrap();
        assert_eq!(heard, bytes);
        // Two readers do not get in each other's way.
        let (mut early, mut late) = (buffer.reader(), buffer.reader());
        early.seek(SeekFrom::Start(10)).unwrap();
        late.seek(SeekFrom::End(-10)).unwrap();
        let (mut first, mut last) = ([0; 5], [0; 5]);
        early.read_exact(&mut first).unwrap();
        late.read_exact(&mut last).unwrap();
        assert_eq!(
            (&first[..], &last[..]),
            (&bytes[10..15], &bytes[99_990..99_995])
        );
        early.read_exact(&mut first).unwrap();
        assert_eq!(first, bytes[15..20]);
        std::fs::remove_file(&path).unwrap();
        assert!(!buffer.failed() && GrowingBuffer::open(&path).is_err());
    }

    #[test]
    fn a_newer_reader_releases_the_one_left_behind() {
        let buffer = GrowingBuffer::for_playback(1000, 0);
        buffer.append(b"heard");
        let mut old = buffer.reader();
        let blocked = std::thread::spawn(move || {
            let mut heard = Vec::new();
            let result = old.read_to_end(&mut heard);
            (heard, result.is_err())
        });
        while !buffer.lock().waiting {
            std::thread::yield_now();
        }
        let _seek = buffer.reader();
        assert_eq!(blocked.join().unwrap(), (b"heard".to_vec(), true));
        // It was not the stream that failed.
        assert!(!buffer.failed());
    }

    #[test]
    fn keeps_owned_allocations_and_seeks_across_boundaries() {
        let original = vec![1, 2, 3];
        let ptr = original.as_ptr();
        let local = GrowingBuffer::from_vec(original);
        assert_eq!(local.lock().chunks[&0].as_ptr(), ptr);
        let stream = GrowingBuffer::with_capacity(6);
        let mut reader = stream.reader();
        assert_eq!(reader.read(&mut []).unwrap(), 0);
        stream.append_bytes(Bytes::new());
        let range = Bytes::from_static(b"abc");
        let ptr = range.as_ptr();
        stream.append_bytes(range);
        assert_eq!(stream.lock().chunks[&0].as_ptr(), ptr);
        stream.append(b"def");
        let mut result = [0; 4];
        reader.seek(SeekFrom::Start(1)).unwrap();
        reader.read_exact(&mut result).unwrap();
        assert_eq!(&result, b"bcde");
        reader.seek(SeekFrom::End(-4)).unwrap();
        reader.read_exact(&mut result).unwrap();
        assert_eq!(&result, b"cdef");
        // The announced length is enough to recognize the end.
        assert_eq!(reader.read(&mut result).unwrap(), 0);
        let mut first = [0];
        stream.reader().read_exact(&mut first).unwrap();
        assert_eq!(first, *b"a");
    }

    #[test]
    fn a_truncated_transfer_is_not_a_natural_end_of_track() {
        let buffer = GrowingBuffer::for_playback(8, 0);
        buffer.append(b"part");
        buffer.fail("connection reset");
        assert!(buffer.wait_until_ready().is_err());
        let mut heard = Vec::new();
        buffer.reader().read_to_end(&mut heard).unwrap();
        assert_eq!(heard, b"part");
        assert!(buffer.failed());
        assert!(!GrowingBuffer::from_vec(heard).failed());
    }
}

/// Transfers from a local server that misbehaves like the real one.
#[cfg(test)]
mod transfer_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};

    enum Reply {
        Whole,
        Status(u16),
        /// Close the connection after this many bytes.
        Cut(usize),
    }

    type Requests = Arc<Mutex<Vec<(String, Range<u64>)>>>;

    fn serve(
        file: Vec<u8>,
        reply: impl Fn(&str, &Range<u64>) -> Reply + Send + Sync + 'static,
    ) -> (String, Requests) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Requests::default();
        let log = Arc::clone(&requests);
        let shared = Arc::new((file, reply));
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let (shared, log) = (Arc::clone(&shared), Arc::clone(&log));
                std::thread::spawn(move || {
                    let _ = answer(socket.unwrap(), &shared.0, &shared.1, &log);
                });
            }
        });
        (url, requests)
    }

    fn answer(
        mut socket: TcpStream,
        file: &[u8],
        reply: &impl Fn(&str, &Range<u64>) -> Reply,
        log: &Requests,
    ) -> io::Result<()> {
        let mut lines = BufReader::new(socket.try_clone()?).lines();
        while let Some(request) = lines.next() {
            let path = request?.split(' ').nth(1).unwrap().to_owned();
            let mut range = 0..file.len() as u64;
            for line in lines.by_ref() {
                let line = line?.to_ascii_lowercase();
                if line.is_empty() {
                    break;
                }
                if let Some((start, end)) = line
                    .strip_prefix("range: bytes=")
                    .and_then(|range| range.split_once('-'))
                {
                    range = start.parse().unwrap()..end.parse::<u64>().unwrap() + 1;
                }
            }
            let body = &file[range.start as usize..range.end as usize];
            let reply = reply(&path, &range);
            log.lock().unwrap().push((path, range));
            if let Reply::Status(status) = reply {
                write!(socket, "HTTP/1.1 {status} No\r\nContent-Length: 0\r\n\r\n")?;
                continue;
            }
            write!(
                socket,
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )?;
            if let Reply::Cut(len) = reply {
                return socket.write_all(&body[..len]);
            }
            socket.write_all(body)?;
        }
        Ok(())
    }

    fn noise(len: usize) -> Vec<u8> {
        let mut state = 1u32;
        std::iter::repeat_with(|| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .take(len)
        .collect()
    }

    async fn no_renewal(_: Arc<AudioStream>, _: bool) -> Result<Arc<AudioStream>> {
        panic!("the stream still works")
    }

    fn content(buffer: &GrowingBuffer) -> Vec<u8> {
        let mut bytes = Vec::new();
        buffer.reader().read_to_end(&mut bytes).unwrap();
        bytes
    }

    /// The freeze behind this rewrite: a forward seek had to wait for
    /// everything in between, one small range after another.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_forward_seek_plays_without_downloading_the_gap() {
        use crate::audio::{Audio, difference, rest, test_webm};
        let file = test_webm(60);
        let total = file.len() as u64;
        let bitrate = test_stream(String::new(), total).bitrate;
        let [read_ahead, play_range] =
            [READ_AHEAD, PLAY_RANGE].map(|time| time.as_secs() * bitrate / 8);
        assert!(total > 4 * (read_ahead + play_range), "{total} bytes");
        let whole = GrowingBuffer::from_vec(file.clone());
        let expected = rest(&mut Audio::open(whole.reader()).unwrap());
        let expected = &expected[52 * 48_000..][..24_000];
        let (url, requests) = serve(file, |_, _| Reply::Whole);
        let buffer = GrowingBuffer::for_playback(total as usize, bitrate);
        let playing = buffer.clone();
        let fetch =
            tokio::spawn(
                async move { transfer(test_stream(url, total), &playing, no_renewal).await },
            );
        let player = buffer.clone();
        let heard = tokio::task::spawn_blocking(move || {
            let mut start = Audio::open(player.reader()).unwrap();
            assert!((0..25).all(|_| start.read().is_some()));
            let position = Duration::from_secs(52);
            let mut audio = Audio::open_at(player.reader(), position, |rate| rate).unwrap();
            // The old decoder is not left waiting for its next bytes.
            assert!(rest(&mut start).len() < 52 * 48_000);
            let mut heard = Vec::new();
            while heard.len() < 24_000 {
                heard.extend_from_slice(audio.read().unwrap());
            }
            heard
        });
        let heard = timeout(Duration::from_secs(20), heard)
            .await
            .unwrap()
            .unwrap();
        let error = difference(&heard, expected);
        assert!(error < 0.02, "{error}");
        let requests = requests.lock().unwrap();
        let skipped = read_ahead + 2 * play_range..total * 3 / 4 - play_range;
        assert!(
            requests
                .iter()
                .all(|(_, range)| range.end <= skipped.start || range.start >= skipped.end),
            "requested {requests:?} of {total}"
        );
        fetch.abort();
    }

    #[tokio::test]
    async fn an_interrupted_range_continues_from_the_missing_byte() {
        let file = noise(300_000);
        let cut = Mutex::new(vec![Reply::Status(503), Reply::Cut(70_000)]);
        let (url, requests) = serve(file.clone(), move |_, _| {
            cut.lock().unwrap().pop().unwrap_or(Reply::Whole)
        });
        let buffer = GrowingBuffer::with_capacity(file.len());
        transfer(test_stream(url, 300_000), &buffer, no_renewal)
            .await
            .unwrap();
        assert_eq!(content(&buffer), file);
        let starts: Vec<_> = requests.lock().unwrap().iter().map(|r| r.1.start).collect();
        assert_eq!(starts, [0, 70_000, 70_000]);
    }

    /// What a distrusted session, an expired signature or a switch from
    /// Wi-Fi to mobile data look like in the middle of a song.
    #[tokio::test]
    async fn a_refused_url_is_replaced_once_and_nothing_is_fetched_twice() {
        let file = noise(6 * DOWNLOAD_RANGE as usize);
        let total = file.len() as u64;
        let (url, requests) = serve(file.clone(), |path, range| {
            if path == "/old" && range.end > 900_000 {
                Reply::Status(403)
            } else {
                Reply::Whole
            }
        });
        let renewals = Mutex::new(Vec::new());
        let buffer = GrowingBuffer::with_capacity(file.len());
        transfer(
            test_stream(format!("{url}/old"), total),
            &buffer,
            |stale, refused| {
                renewals.lock().unwrap().push((stale, refused));
                let fresh = test_stream(format!("{url}/new"), total);
                async { Ok(fresh) }
            },
        )
        .await
        .unwrap();
        assert_eq!(content(&buffer), file);
        let renewals = renewals.into_inner().unwrap();
        let renewals: Vec<_> = renewals
            .iter()
            .map(|(s, refused)| (&s.url, *refused))
            .collect();
        assert_eq!(renewals, [(&format!("{url}/old"), true)]);
        let mut served: Vec<_> = requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, range)| path == "/new" || range.end <= 900_000)
            .map(|(_, range)| range.start)
            .collect();
        served.sort_unstable();
        let expected: Vec<_> = (0..total).step_by(DOWNLOAD_RANGE as usize).collect();
        assert_eq!(served, expected);
    }

    #[tokio::test]
    async fn a_download_ends_up_in_its_file() {
        // The last range is shorter than the others.
        let file = noise(5 * DOWNLOAD_RANGE as usize + 4321);
        let total = file.len() as u64;
        let (url, _) = serve(file.clone(), |_, _| Reply::Whole);
        let path = std::env::temp_dir().join("sonzeira-download.partial");
        let saved = tokio::fs::File::create(&path).await.unwrap();
        save(test_stream(url.clone(), total), saved, no_renewal)
            .await
            .unwrap();
        assert!(std::fs::read(&path).unwrap() == file);
        // This one cannot be written to, like a full disk. Do not insist.
        let full = tokio::fs::File::open(&path).await.unwrap();
        let result = save(test_stream(url, total), full, no_renewal);
        let result = timeout(Duration::from_secs(5), result).await.unwrap();
        assert!(result.unwrap_err().is::<io::Error>());
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn a_final_refusal_reaches_the_listener() {
        let (url, requests) = serve(noise(1000), |_, _| Reply::Status(403));
        // YouTube refuses the new network as well.
        let buffer = GrowingBuffer::for_playback(1000, 0);
        let refused = transfer(test_stream(url.clone(), 1000), &buffer, async |_, _| {
            Err(AudioUnavailable::VerificationRequired.into())
        })
        .await
        .unwrap_err();
        assert!(matches!(
            refused.downcast_ref(),
            Some(AudioUnavailable::VerificationRequired)
        ));
        assert!(buffer.failed() && buffer.wait_until_ready().is_err());
        // Another recording must not continue this one.
        let buffer = GrowingBuffer::for_playback(1000, 0);
        let other = url.clone();
        let changed = transfer(test_stream(url, 1000), &buffer, async |_, _| {
            Ok(test_stream(other.clone(), 999))
        });
        assert!(changed.await.unwrap_err().to_string().contains("changed"));
        assert_eq!(requests.lock().unwrap().len(), 2);
    }
}
