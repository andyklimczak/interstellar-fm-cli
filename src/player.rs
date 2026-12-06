use crate::config::MeterMode;
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{
        UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    process::{Child, ChildStdout, Command},
    sync::mpsc,
    task::JoinHandle,
};

// Playback is the untouched first output. Only the analysis branch is downmixed,
// resampled and split; cap its output to 150 ms windows and send it over stdout.
const BAND_FILTER: &str = concat!(
    "@meter:lavfi=[asplit=2[out][analysis];",
    "[analysis]aformat=sample_rates=24000:channel_layouts=mono,",
    "asetnsamples=n=3600:p=0,acrossover=split='200 2500'[bass][mids][treble];",
    "[bass][mids][treble]amerge=inputs=3,ametadata=mode=delete,",
    "astats=metadata=1:reset=1:measure_perchannel=RMS_level:measure_overall=none,",
    r"ametadata=mode=print:file='pipe\:1':direct=1,anullsink]",
);
const LOUDNESS_FILTER: &str =
    "@meter:lavfi=[astats=metadata=1:reset=1:measure_perchannel=none:measure_overall=RMS_level]";

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AudioMeter {
    Loudness(f32),
    Bands([f32; 3]),
}

#[derive(Debug)]
pub enum PlayerEvent {
    Started,
    Paused(bool),
    Buffering(bool),
    StationName(Option<String>),
    Metadata(String),
    AudioLevel(Option<AudioMeter>),
    Failed(String),
}
#[derive(Debug)]
pub enum Control {
    Pause,
    Volume(u8),
    Mute(bool),
    Quit,
}

pub struct PlaybackOptions {
    pub volume: u8,
    pub muted: bool,
    pub meter: Option<MeterMode>,
}

#[derive(Default)]
pub struct Player {
    task: Option<JoinHandle<()>>,
    commands: Option<mpsc::Sender<Control>>,
}
impl Player {
    pub fn play(
        &mut self,
        client: reqwest::Client,
        path: String,
        url: String,
        generation: u64,
        options: PlaybackOptions,
        events: mpsc::Sender<(u64, PlayerEvent)>,
    ) {
        // A fresh child per station isolates late mpv events from a replacement stream.
        if let Some(task) = self.task.take() {
            task.abort();
        }
        let (tx, rx) = mpsc::channel(32);
        self.commands = Some(tx);
        self.task = Some(tokio::spawn(async move {
            if let Err(error) =
                session(client, &path, &url, options, rx, generation, events.clone()).await
            {
                let _ = events
                    .send((generation, PlayerEvent::Failed(format!("{error:#}"))))
                    .await;
            }
        }));
    }
    pub fn control(&self, command: Control) {
        if let Some(tx) = &self.commands {
            let _ = tx.try_send(command);
        }
    }
    pub fn stop(&mut self) {
        self.commands = None;
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
    pub async fn shutdown(&mut self) {
        self.control(Control::Quit);
        if let Some(mut task) = self.task.take()
            && tokio::time::timeout(Duration::from_secs(2), &mut task)
                .await
                .is_err()
        {
            task.abort();
            let _ = task.await;
        }
        self.commands = None;
    }
}
impl Drop for Player {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Session {
    child: Child,
    lines: tokio::io::Lines<BufReader<OwnedReadHalf>>,
    band_output: Option<tokio::io::Lines<BufReader<ChildStdout>>>,
    writer: OwnedWriteHalf,
    next_id: u64,
    _dir: tempfile::TempDir,
}
impl Session {
    async fn open(path: &str, capture_bands: bool) -> Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("interstellarfm-")
            .tempdir()?;
        let socket = dir.path().join("mpv.sock");
        let mut child = Command::new(path)
            .args([
                "--no-config",
                "--load-scripts=no",
                "--ytdl=no",
                "--idle=yes",
                "--no-video",
                "--audio-display=no",
                "--input-terminal=no",
                "--terminal=no",
                "--load-unsafe-playlists=no",
                // HLS must be able to fetch segments. Restrict protocols instead of
                // disabling references entirely (which also disables HLS).
                "--access-references=yes",
                "--demuxer-lavf-o=protocol_whitelist=[http,https,tcp,tls,crypto,httpproxy]",
                "--network-timeout=10",
            ])
            .arg(format!("--input-ipc-server={}", socket.display()))
            .stdin(Stdio::null())
            .stdout(if capture_bands {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("Cannot start mpv. Install mpv or set mpv_path in config.toml")?;
        let stream = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(status) = child.try_wait()? {
                    bail!("mpv exited during startup: {status}");
                }
                if let Ok(stream) = UnixStream::connect(&socket).await {
                    return Ok(stream);
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .context("mpv IPC socket did not become ready")??;
        let (reader, writer) = stream.into_split();
        let band_output = child
            .stdout
            .take()
            .map(|stdout| BufReader::new(stdout).lines());
        Ok(Self {
            child,
            lines: BufReader::new(reader).lines(),
            band_output,
            writer,
            next_id: 0,
            _dir: dir,
        })
    }
    async fn command(&mut self, command: Value) -> Result<u64> {
        self.next_id += 1;
        let mut bytes =
            serde_json::to_vec(&json!({"command": command, "request_id": self.next_id}))?;
        bytes.push(b'\n');
        tokio::time::timeout(Duration::from_secs(2), self.writer.write_all(&bytes))
            .await
            .context("mpv command timed out")??;
        Ok(self.next_id)
    }
}

async fn session(
    client: reqwest::Client,
    path: &str,
    url: &str,
    options: PlaybackOptions,
    mut commands: mpsc::Receiver<Control>,
    generation: u64,
    events: mpsc::Sender<(u64, PlayerEvent)>,
) -> Result<()> {
    let stream_url = crate::playlist::stream_url(url)?;
    let mut session = Session::open(path, options.meter == Some(MeterMode::Bands)).await?;
    for (i, property) in [
        "pause",
        "paused-for-cache",
        "metadata",
        "media-title",
        "file-format",
    ]
    .iter()
    .enumerate()
    {
        session
            .command(json!(["observe_property", i + 1, property]))
            .await?;
    }
    session
        .command(json!(["set_property", "volume", options.volume]))
        .await?;
    session
        .command(json!(["set_property", "mute", options.muted]))
        .await?;
    let filter = options.meter.map(|mode| match mode {
        MeterMode::Bands => BAND_FILTER,
        MeterMode::Loudness => LOUDNESS_FILTER,
    });
    let mut meter_setup = if let Some(filter) = filter {
        Some(session.command(json!(["af", "add", filter])).await?)
    } else {
        None
    };
    session.command(json!(["loadfile", url, "replace"])).await?;
    let mut metadata = PlaybackMetadata::default();
    let mut station_name = None;
    let hls_updates = crate::hls::metadata(client, stream_url);
    tokio::pin!(hls_updates);
    let mut started = false;
    let mut paused = false;
    let mut buffering = false;
    let mut meter_enabled = false;
    let mut meter_request = None;
    let mut band_frame = BandFrame::default();
    let mut latest_bands = None;
    let mut meter_tick = tokio::time::interval(Duration::from_millis(150));
    meter_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut watchdog = tokio::time::interval(Duration::from_secs(1));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        tokio::select! {
            command = commands.recv() => {
                match command {
                    Some(Control::Pause) => { session.command(json!(["cycle", "pause"])).await?; }
                    Some(Control::Volume(value)) => { session.command(json!(["set_property", "volume", value])).await?; }
                    Some(Control::Mute(value)) => { session.command(json!(["set_property", "mute", value])).await?; }
                    Some(Control::Quit) | None => {
                        let _ = session.command(json!(["quit"])).await;
                        let _ = tokio::time::timeout(Duration::from_secs(1), session.child.wait()).await;
                        return Ok(());
                    }
                }
            }
            line = session.lines.next_line() => {
                let Some(line) = line? else { bail!("mpv disconnected; press Enter to retry"); };
                let value: Value = serde_json::from_str(&line).context("Invalid mpv IPC response")?;
                let request_id = value["request_id"].as_u64();
                let error = value["error"].as_str();
                if request_id.is_some() && request_id == meter_setup {
                    meter_setup = None;
                    meter_enabled = error == Some("success");
                    continue;
                }
                if request_id.is_some() && request_id == meter_request {
                    meter_request = None;
                    if !paused && !buffering {
                        // Meter telemetry is optional and must never delay playback/control events.
                        let level = audio_level(&value).map(AudioMeter::Loudness);
                        let _ = events.try_send((generation, PlayerEvent::AudioLevel(level)));
                    }
                    continue;
                }
                if let Some(error) = error && error != "success" { bail!("mpv: {error}"); }
                let event = match value["event"].as_str() {
                    Some("playback-restart") if !started => { started = true; Some(PlayerEvent::Started) }
                    Some("end-file") => {
                        let reason = value["reason"].as_str().unwrap_or("unknown");
                        bail!("Stream ended ({reason}): {}", value["file_error"].as_str().unwrap_or("press Enter to retry"));
                    }
                    Some("property-change") => metadata.property_event(&value),
                    _ => None,
                };
                if let Some(event) = event {
                    match event {
                        PlayerEvent::Paused(value) => paused = value,
                        PlayerEvent::Buffering(value) => buffering = value,
                        _ => {}
                    }
                    if paused || buffering {
                        latest_bands = None;
                    }
                    let _ = events.send((generation, event)).await;
                }
            }
            update = hls_updates.next(), if started && metadata.is_hls => {
                // A failed metadata fetch shouldn't interrupt audio or erase the last metadata.
                if let Some(Ok(update)) = update {
                    metadata.hls_track = update.track;
                    if station_name != update.station_name {
                        station_name = update.station_name;
                        let _ = events.send((generation, PlayerEvent::StationName(station_name.clone()))).await;
                    }
                }
            }
            // Drain the analyzer pipe even while paused/connecting, so it can't block mpv.
            line = async { session.band_output.as_mut().unwrap().next_line().await }, if session.band_output.is_some() => {
                match line {
                    Ok(Some(line)) => {
                        if let Some(bands) = band_frame.push(&line) && started && !paused && !buffering {
                            latest_bands = Some(bands);
                        }
                    }
                    _ => {
                        session.band_output = None;
                        latest_bands = None;
                        let _ = events.try_send((generation, PlayerEvent::AudioLevel(None)));
                    }
                }
            }
            _ = meter_tick.tick(), if meter_enabled && started && !paused && !buffering && meter_request.is_none() => {
                match options.meter {
                    Some(MeterMode::Bands) => {
                        if let Some(bands) = latest_bands.take() {
                            let _ = events.try_send((generation, PlayerEvent::AudioLevel(Some(AudioMeter::Bands(bands)))));
                        }
                    }
                    Some(MeterMode::Loudness) => {
                        meter_request = Some(session.command(json!(["get_property", "af-metadata/meter"])).await?);
                    }
                    None => {}
                }
            }
            _ = watchdog.tick() => {
                if !started && tokio::time::Instant::now() >= deadline { bail!("Stream did not start within 30 seconds"); }
                if let Some(status) = session.child.try_wait()? { bail!("mpv exited: {status}"); }
            }
        }
        if started && let Some(event) = metadata.changed() {
            let _ = events.send((generation, event)).await;
        }
    }
}

fn audio_level(value: &Value) -> Option<f32> {
    if value["error"] != "success" {
        return None;
    }
    parse_db(value["data"]["lavfi.astats.Overall.RMS_level"].as_str()?)
}

fn parse_db(value: &str) -> Option<f32> {
    let db: f32 = value.parse().ok()?;
    // FFmpeg reports -inf for digital silence; other non-finite values aren't levels.
    (db.is_finite() || db == f32::NEG_INFINITY).then_some(db)
}

#[derive(Default)]
struct BandFrame([Option<f32>; 3]);

impl BandFrame {
    fn push(&mut self, line: &str) -> Option<[f32; 3]> {
        if line.starts_with("frame:") {
            self.0 = [None; 3];
            return None;
        }
        let (channel, value) = line
            .strip_prefix("lavfi.astats.")?
            .split_once(".RMS_level=")?;
        let index = match channel {
            "1" => 0,
            "2" => 1,
            "3" => 2,
            _ => return None,
        };
        self.0[index] = parse_db(value);
        if let [Some(bass), Some(mids), Some(treble)] = self.0 {
            self.0 = [None; 3];
            Some([bass, mids, treble])
        } else {
            None
        }
    }
}

#[derive(Default)]
struct PlaybackMetadata {
    is_hls: bool,
    media_title: Option<String>,
    tag_title: Option<String>,
    hls_track: Option<String>,
    displayed: String,
}

impl PlaybackMetadata {
    fn property_event(&mut self, value: &Value) -> Option<PlayerEvent> {
        let data = &value["data"];
        match value["name"].as_str()? {
            "pause" => return data.as_bool().map(PlayerEvent::Paused),
            "paused-for-cache" => return data.as_bool().map(PlayerEvent::Buffering),
            "file-format" => self.is_hls = data.as_str() == Some("hls"),
            "media-title" => self.media_title = clean_title(data),
            "metadata" => {
                self.tag_title = ["icy-title", "title", "TITLE"]
                    .iter()
                    .find_map(|key| clean_title(&data[*key]));
            }
            _ => {}
        }
        None
    }

    fn changed(&mut self) -> Option<PlayerEvent> {
        let title = self
            .hls_track
            .as_deref()
            .or(self.tag_title.as_deref())
            // For HLS, mpv typically supplies the playlist filename as its media title.
            .or(if self.is_hls {
                None
            } else {
                self.media_title.as_deref()
            })
            .unwrap_or_default();
        if title == self.displayed {
            return None;
        }
        self.displayed = title.to_owned();
        Some(PlayerEvent::Metadata(self.displayed.clone()))
    }
}

fn clean_title(value: &Value) -> Option<String> {
    let title = crate::model::clean(value.as_str()?);
    let title = title.trim();
    (!title.is_empty()).then(|| title.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_metadata_and_pause_events() {
        let mut metadata = PlaybackMetadata::default();
        assert!(matches!(
            metadata.property_event(&json!({"name":"pause", "data":true})),
            Some(PlayerEvent::Paused(true))
        ));
        metadata.property_event(&json!({"name":"metadata", "data":{"icy-title":"Artist — Track"}}));
        metadata.property_event(&json!({"name":"media-title", "data":"Radio"}));
        assert!(
            matches!(metadata.changed(), Some(PlayerEvent::Metadata(s)) if s == "Artist — Track")
        );
        assert!(metadata.changed().is_none());
    }

    #[test]
    fn hls_prefers_playlist_metadata_and_never_displays_the_filename() {
        let mut metadata = PlaybackMetadata::default();
        metadata.property_event(&json!({"name":"media-title", "data":"index.m3u8"}));
        metadata.property_event(&json!({"name":"file-format", "data":"hls"}));
        metadata.property_event(&json!({"name":"metadata", "data":{"variant_bitrate":"0"}}));
        assert!(metadata.changed().is_none());

        metadata.hls_track = Some("Artist — Track".into());
        metadata.property_event(&json!({"name":"metadata", "data":{"title":"Embedded title"}}));
        assert!(
            matches!(metadata.changed(), Some(PlayerEvent::Metadata(s)) if s == "Artist — Track")
        );

        metadata.hls_track = None;
        assert!(
            matches!(metadata.changed(), Some(PlayerEvent::Metadata(s)) if s == "Embedded title")
        );
        metadata.property_event(&json!({"name":"metadata", "data":{}}));
        assert!(matches!(metadata.changed(), Some(PlayerEvent::Metadata(s)) if s.is_empty()));
    }
    #[test]
    fn parses_rms_and_silence_and_ignores_unavailable_meter_metadata() {
        let response =
            |level| json!({"error": "success", "data": {"lavfi.astats.Overall.RMS_level": level}});
        assert_eq!(audio_level(&response("-21.5")), Some(-21.5));
        assert_eq!(audio_level(&response("-inf")), Some(f32::NEG_INFINITY));
        for level in ["", "NaN", "inf", "not a number"] {
            assert_eq!(audio_level(&response(level)), None);
        }
        assert_eq!(audio_level(&json!({"error": "property unavailable"})), None);
        assert_eq!(audio_level(&json!({"error": "success", "data": {}})), None);
    }

    #[test]
    fn band_samples_require_three_levels_from_the_same_frame() {
        let mut frame = BandFrame::default();
        assert_eq!(frame.push("frame:0"), None);
        assert_eq!(frame.push("lavfi.astats.1.RMS_level=-20"), None);
        assert_eq!(frame.push("lavfi.astats.2.RMS_level=-5"), None);
        assert_eq!(frame.push("frame:1"), None);
        assert_eq!(frame.push("lavfi.astats.3.RMS_level=-33"), None);
        assert_eq!(frame.push("lavfi.astats.1.RMS_level=-inf"), None);
        assert_eq!(frame.push("lavfi.astats.2.RMS_level=NaN"), None);
        assert_eq!(
            frame.push("lavfi.astats.2.RMS_level=-22"),
            Some([f32::NEG_INFINITY, -22.0, -33.0])
        );
        assert_eq!(frame.push("lavfi.astats.1.RMS_level=-20"), None);
    }

    #[tokio::test]
    async fn missing_mpv_reports_actionable_error() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut player = Player::default();
        player.play(
            reqwest::Client::new(),
            "/no/such/mpv".into(),
            "https://example.com/live".into(),
            7,
            PlaybackOptions {
                volume: 70,
                muted: false,
                meter: Some(MeterMode::Bands),
            },
            tx,
        );
        let (generation, event) = rx.recv().await.unwrap();
        assert_eq!(generation, 7);
        assert!(matches!(event, PlayerEvent::Failed(s) if s.contains("Install mpv")));
        player.shutdown().await;
    }
}
