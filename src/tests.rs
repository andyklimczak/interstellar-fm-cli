use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

pub async fn request_headers(socket: &mut tokio::net::TcpStream) -> String {
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        bytes.push(socket.read_u8().await.expect("HTTP request ended early"));
        assert!(bytes.len() < 16384, "HTTP headers too large");
    }
    String::from_utf8(bytes).unwrap()
}

fn fixture() -> (Engine, App, Station) {
    let client = reqwest::Client::new();
    let (workers, _worker_rx) = mpsc::channel(8);
    let (player_events, _player_rx) = mpsc::channel(8);
    let engine = Engine {
        radio: radio_browser::RadioBrowser::new(client.clone(), None),
        client,
        player: Player::default(),
        workers,
        player_events,
        search_task: None,
        import_task: None,
        refresh_task: None,
        generation: 4,
        recorded: false,
        attempt_started: false,
        retries: 0,
        retry_due: None,
        offline: true,
    };
    let station = Station::custom(
        playlist::stream_url("https://example.com/live").unwrap(),
        "Test radio",
        None,
    );
    let mut app = App::new(config::Config::default(), Library::default());
    app.current = Some(station.clone());
    app.playback = "CONNECTING".into();
    (engine, app, station)
}

#[test]
fn audio_levels_are_isolated_by_session_and_playback_state() {
    let (mut engine, mut app, _) = fixture();
    let bands = player::AudioMeter::Bands([-33.0, -20.0, -27.0]);
    let loudness = player::AudioMeter::Loudness(-12.0);
    engine.player_event(&mut app, 4, PlayerEvent::AudioLevel(Some(bands)));
    assert_eq!(app.audio_level, None);
    engine.player_event(&mut app, 4, PlayerEvent::Started);
    engine.player_event(&mut app, 3, PlayerEvent::AudioLevel(Some(bands)));
    assert_eq!(app.audio_level, None);
    engine.player_event(&mut app, 4, PlayerEvent::AudioLevel(Some(bands)));
    assert_eq!(app.audio_level, Some(bands));
    engine.player_event(&mut app, 4, PlayerEvent::Buffering(true));
    engine.player_event(&mut app, 4, PlayerEvent::AudioLevel(Some(bands)));
    assert_eq!(app.audio_level, None);
    engine.player_event(&mut app, 4, PlayerEvent::Buffering(false));
    engine.player_event(&mut app, 4, PlayerEvent::AudioLevel(Some(loudness)));
    assert_eq!(app.audio_level, Some(loudness));
    engine.effect(&mut app, Effect::Stop);
    assert_eq!(app.audio_level, None);
    assert_eq!(app.library.history.len(), 1);
}

#[test]
fn only_successful_current_attempt_records_history() {
    let (mut engine, mut app, station) = fixture();
    engine.player_event(&mut app, 3, PlayerEvent::Started);
    assert!(app.library.history.is_empty());
    engine.player_event(&mut app, 4, PlayerEvent::Buffering(false));
    assert_eq!(app.playback, "CONNECTING");
    engine.player_event(&mut app, 4, PlayerEvent::Started);
    assert_eq!(app.library.history[0].station.id, station.id);
    app.library.history[0].last_played_at = 1;
    engine.player_event(&mut app, 4, PlayerEvent::Started);
    assert_eq!(app.library.history.len(), 1);
    assert_eq!(app.library.history[0].last_played_at, 1);
}

#[test]
fn history_cursor_follows_the_played_station_to_the_top_of_filtered_results() {
    let (mut engine, mut app, station) = fixture();
    let newer_station = |name: &str| {
        Station::custom(
            playlist::stream_url("https://example.com/other").unwrap(),
            name,
            None,
        )
    };
    app.library.record(station.clone(), 30);
    app.library.record(newer_station("Newer radio"), 30);
    app.library.record(newer_station("Hidden station"), 30);
    app.section = app::Section::History;
    let history = app.section.index();
    app.filters[history] = "radio".into();
    app.tables[history].select(Some(1));
    assert_eq!(app.selected().unwrap().id, station.id);

    engine.player_event(&mut app, 4, PlayerEvent::Started);
    engine.effect(&mut app, Effect::Pause);

    assert_eq!(app.library.history[0].station.id, station.id);
    assert_eq!(app.tables[history].selected(), Some(0));
    let effects = app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(effects.as_slice(), [Effect::Play(s)] if s.id == station.id));
}

#[test]
fn history_cursor_stays_on_a_different_station_if_moved_while_connecting() {
    let (mut engine, mut app, station) = fixture();
    let other = Station::custom(
        playlist::stream_url("https://example.com/other").unwrap(),
        "Newer station",
        None,
    );
    app.library.record(station, 30);
    app.library.record(other.clone(), 30);
    app.section = app::Section::History;
    assert_eq!(app.selected().unwrap().id, other.id);
    engine.player_event(&mut app, 4, PlayerEvent::Started);
    assert_eq!(app.tables[app.section.index()].selected(), Some(1));
    assert_eq!(app.selected().unwrap().id, other.id);
}

#[test]
fn stop_invalidates_late_events_and_pending_reconnects() {
    let (mut engine, mut app, _) = fixture();
    engine.player_event(&mut app, 4, PlayerEvent::Failed("connection lost".into()));
    assert!(engine.retry_due.is_some());
    engine.effect(&mut app, Effect::Stop);
    assert!(engine.retry_due.is_none());
    engine.player_event(&mut app, 4, PlayerEvent::Started);
    engine.player_event(&mut app, 4, PlayerEvent::Failed("old failure".into()));
    assert_eq!(app.playback, "STOPPED");
    assert!(app.library.history.is_empty());
}

#[tokio::test]
async fn resuming_a_paused_station_starts_a_new_session_without_recording_again() {
    let (mut engine, mut app, station) = fixture();
    let initial = engine.generation;
    engine.player_event(&mut app, initial, PlayerEvent::Started);
    app.library.history[0].last_played_at = 1;

    for resume in [Effect::Pause, Effect::Play(Box::new(station.clone()))] {
        let previous = engine.generation;
        engine.player_event(
            &mut app,
            previous,
            PlayerEvent::Metadata("Old track".into()),
        );
        engine.effect(&mut app, Effect::Pause);
        assert_eq!(app.playback, "PAUSED");
        assert_eq!(app.current.as_ref().unwrap().id, station.id);
        assert!(app.metadata.is_empty());
        engine.player_event(
            &mut app,
            previous,
            PlayerEvent::Failed("old failure".into()),
        );
        assert_eq!(app.playback, "PAUSED");
        assert!(engine.retry_due.is_none());

        let disconnected = engine.generation;
        engine.effect(&mut app, resume);
        assert_eq!(app.playback, "CONNECTING");
        assert!(engine.generation > disconnected);
        engine.player_event(
            &mut app,
            previous,
            PlayerEvent::Metadata("Stale track".into()),
        );
        assert!(app.metadata.is_empty());
        let current = engine.generation;
        engine.player_event(&mut app, current, PlayerEvent::Started);
        assert_eq!(app.playback, "PLAYING");
        assert_eq!(app.library.history.len(), 1);
        assert_eq!(app.library.history[0].last_played_at, 1);
    }
}

#[tokio::test]
async fn pause_cancels_reconnect_and_resume_records_first_success() {
    let (mut engine, mut app, station) = fixture();
    engine.player_event(&mut app, 4, PlayerEvent::Failed("connection lost".into()));
    assert!(engine.retry_due.is_some());
    engine.effect(&mut app, Effect::Pause);
    assert_eq!(app.playback, "PAUSED");
    assert!(engine.retry_due.is_none());
    engine.player_event(&mut app, 4, PlayerEvent::Started);
    assert!(app.library.history.is_empty());

    engine.effect(&mut app, Effect::Pause);
    assert_eq!(app.playback, "CONNECTING");
    assert_eq!(engine.retries, 0);
    let current = engine.generation;
    engine.player_event(&mut app, current, PlayerEvent::Started);
    assert_eq!(app.library.history[0].station.id, station.id);
}

#[test]
fn stream_station_names_only_replace_the_hostname_in_now_playing() {
    let (mut engine, mut app, station) = fixture();
    engine.player_event(
        &mut app,
        4,
        PlayerEvent::StationName(Some("Andy DnB".into())),
    );
    assert!(
        app.stream_station_name.is_none(),
        "keep a user-supplied name"
    );

    let unnamed = Station::custom(playlist::stream_url(&station.url).unwrap(), "", None);
    app.current = Some(unnamed);
    engine.player_event(
        &mut app,
        4,
        PlayerEvent::StationName(Some("Andy DnB".into())),
    );
    assert_eq!(app.stream_station_name.as_deref(), Some("Andy DnB"));
    assert_eq!(app.current.as_ref().unwrap().name, "example.com");
    engine.effect(&mut app, Effect::Stop);
    engine.player_event(&mut app, 4, PlayerEvent::StationName(Some("Stale".into())));
    assert!(app.stream_station_name.is_none());
}

#[test]
fn removing_current_favorite_preserves_playback_and_history() {
    let (_engine, mut app, station) = fixture();
    app.library.add(station.clone());
    app.library.record(station.clone(), 30);
    app.playback = "PLAYING".into();
    let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    assert!(app.key(key('d')).is_empty());
    assert!(matches!(app.mode, app::Mode::Confirm(_)));
    assert!(app.key(key('y')).is_empty());
    assert!(app.library.favorites.is_empty());
    assert_eq!(app.library.history.len(), 1);
    assert_eq!(app.current.as_ref().unwrap().id, station.id);
    assert_eq!(app.playback, "PLAYING");
    app.key(key('2'));
    app.key(key('f'));
    assert_eq!(app.library.favorites[0].id, station.id);
}

#[test]
fn custom_keybindings_work_without_remapping_text_input() {
    let mut config = config::Config::default();
    config.keybindings.insert("add".into(), vec!["x".into()]);
    let mut app = App::new(config, Library::default());
    app.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    assert!(matches!(app.mode, app::Mode::Normal));
    app.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    assert!(matches!(app.mode, app::Mode::Add(_)));
    app.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    assert!(matches!(&app.mode, app::Mode::Add(form) if form.source == "x"));
}
