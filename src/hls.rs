use anyhow::{Result, bail};
use futures_util::{Stream, stream};
use std::time::Duration;
use url::Url;

#[derive(Default)]
pub struct Metadata {
    pub station_name: Option<String>,
    pub track: Option<String>,
}

pub fn metadata(client: reqwest::Client, url: Url) -> impl Stream<Item = Result<Metadata>> {
    let interval = tokio::time::interval(Duration::from_secs(5));
    stream::unfold(
        (client, url, interval),
        |(client, url, mut interval)| async move {
            interval.tick().await;
            let metadata = fetch(&client, &url).await;
            interval.reset();
            Some((metadata, (client, url, interval)))
        },
    )
}

async fn fetch(client: &reqwest::Client, url: &Url) -> Result<Metadata> {
    // Read only the playlist at the station URL, not its variants or segments.
    let response = client.get(url.clone()).send().await?.error_for_status()?;
    let body = crate::playlist::read_body(response).await?;
    parse(std::str::from_utf8(&body)?)
}

fn parse(text: &str) -> Result<Metadata> {
    let mut lines = text.trim_start_matches('\u{feff}').lines();
    if lines.next() != Some("#EXTM3U") {
        bail!("Not an HLS playlist");
    }
    let mut metadata = Metadata::default();
    for line in lines {
        if let Some(name) = line.strip_prefix("#EXT-X-KAST-STATION-NAME:") {
            metadata.station_name = clean_field(name);
            continue;
        }
        let Some(attrs) = line.strip_prefix("#EXT-X-DATERANGE:") else {
            continue;
        };
        let mut class = None;
        let mut title = None;
        let mut artist = None;
        for (key, value) in attributes(attrs) {
            match key {
                "CLASS" => class = Some(value),
                "X-TITLE" => title = clean_field(value),
                "X-ARTIST" => artist = clean_field(value),
                _ => {}
            }
        }
        if class == Some("com.kast.nowplaying") {
            // If multiple Kast ranges are listed, use the last one in the manifest.
            metadata.track = match (artist, title) {
                (Some(artist), Some(title)) => Some(format!("{artist} — {title}")),
                (artist, title) => title.or(artist),
            };
        }
    }
    Ok(metadata)
}

fn clean_field(value: &str) -> Option<String> {
    let text = crate::model::clean(value);
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn attributes(mut input: &str) -> impl Iterator<Item = (&str, &str)> {
    std::iter::from_fn(move || {
        let (key, tail) = input.split_once('=')?;
        let key = key.trim();
        if key.is_empty() || key.contains(',') {
            return None;
        }
        let tail = tail.trim_start();
        let (value, rest) = if let Some(quoted) = tail.strip_prefix('"') {
            quoted.split_once('"')?
        } else {
            tail.split_at(tail.find(',').unwrap_or(tail.len()))
        };
        input = match rest.trim_start() {
            "" => "",
            rest => rest.strip_prefix(',')?,
        };
        Some((key, value))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_station_name_without_track_metadata() {
        let metadata = parse(concat!(
            "#EXTM3U\r\n",
            "#EXT-X-KAST-STATION-NAME:Café \"DnB\", Live\r\n",
            "#EXTINF:6.0,\r\nseg00373.ts\r\n"
        ))
        .unwrap();
        assert_eq!(metadata.station_name.as_deref(), Some("Café \"DnB\", Live"));
        assert!(metadata.track.is_none());
    }

    #[test]
    fn reads_kast_title_and_artist_without_splitting_quoted_commas() {
        let text = concat!(
            "\u{feff}#EXTM3U\r\n",
            "#EXT-X-DATERANGE:ID=\"np-1\",CLASS=\"com.kast.nowplaying\",START-DATE=\"2026-12-01T12:58:23Z\",",
            "X-TITLE=\"Atmospheric DnB, Vol. 1\",X-ARTIST=\"DRIIA\",DURATION=3579.384\r\n",
            "#EXTINF:6.0,\r\nseg00373.ts\r\n"
        );
        assert_eq!(
            parse(text).unwrap().track.as_deref(),
            Some("DRIIA — Atmospheric DnB, Vol. 1")
        );
    }

    #[test]
    fn uses_last_kast_entry_and_ignores_unrelated_date_ranges() {
        let text = concat!(
            "#EXTM3U\n",
            "#EXT-X-DATERANGE:CLASS=\"com.kast.nowplaying\",X-TITLE=\"Old mix\"\n",
            "#EXT-X-DATERANGE: X-TITLE=\" \u{1b}[31mNew mix\u{1b}[0m \u{7}\", CLASS=\"com.kast.nowplaying\"\n",
            "#EXT-X-DATERANGE:CLASS=\"other\",X-TITLE=\"Ad\"\n"
        );
        assert_eq!(parse(text).unwrap().track.as_deref(), Some("New mix"));
        let empty = parse("#EXTM3U\n#EXTINF:6.0,\nseg00373.ts\n").unwrap();
        assert!(empty.track.is_none() && empty.station_name.is_none());
        assert!(parse("<html>Server error</html>").is_err());
    }
}
