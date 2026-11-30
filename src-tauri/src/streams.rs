use crate::player::{PlaybackRequest, DEFAULT_USER_AGENT};
use chrono::{DateTime, FixedOffset, NaiveDate};
use dom_query::{Document, Selection};
use regex::Regex;
use reqwest::header::{HeaderValue, REFERER, USER_AGENT};
use serde::Deserialize;
use std::{collections::HashSet, sync::LazyLock, time::Duration};
use tauri::State;
use url::Url;

const SOURCE: &str = "https://new.tructiepnba.me/";

static DATE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b\d{1,2}/\d{1,2}/\d{4}\b").unwrap());
static PLAYER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)(?:_global\.config\s*=\s*\{|new\s+Clappr\.Player\s*\(\s*\{).*?\b(?:file|source)\s*:\s*["']([^"']+)["']"#).unwrap()
});

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamGame {
    game_id: String,
    date: String,
    home: String,
    away: String,
    user_agent: String,
}

pub struct StreamResolver {
    client: reqwest::Client,
}

fn normalized(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn team_name(name: &str) -> String {
    name.to_lowercase()
        .replace('.', "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace("los angeles clippers", "la clippers")
}

fn links(anchors: Selection<'_>, base: &Url) -> Vec<(String, Url)> {
    anchors
        .nodes()
        .iter()
        .filter_map(|anchor| {
            let url = base.join(&anchor.attr("href")?).ok()?;
            (url.origin() == base.origin()).then(|| (normalized(&anchor.text()), url))
        })
        .collect()
}

fn game_pages(html: &str, base: &Url, game: &StreamGame) -> Result<Vec<Url>, String> {
    let tipoff = DateTime::parse_from_rfc3339(&game.date)
        .map_err(|_| "The game has an invalid tip-off time.")?;
    let source_date = tipoff
        .with_timezone(&FixedOffset::east_opt(7 * 3600).unwrap())
        .date_naive();
    let home = team_name(&game.home);
    let away = team_name(&game.away);
    let mut pages = Vec::new();
    let document = Document::from(html);
    for heading in document
        .select(".wp-block-group__inner-container > .wp-block-heading")
        .iter()
    {
        let title = normalized(&heading.text());
        let Some((left, right)) = title.split(" (").next().unwrap().split_once(" vs ") else {
            continue;
        };
        let (left, right) = (team_name(left), team_name(right));
        if !((left == home && right == away) || (left == away && right == home)) {
            continue;
        }
        let section = heading.parent();
        if DATE
            .find(&section.select("p").text())
            .and_then(|d| NaiveDate::parse_from_str(d.as_str(), "%d/%m/%Y").ok())
            != Some(source_date)
        {
            continue;
        }
        pages.extend(
            links(section.select(".wp-block-buttons a[href]"), base)
                .into_iter()
                .filter_map(|(label, url)| {
                    let priority = match label.as_str() {
                        "tiếng anh" | "english" => 0,
                        "click xem" | "xem ngay" => 1,
                        "tiếng việt" | "vietnamese" => 2,
                        _ => return None,
                    };
                    Some((priority, url))
                }),
        );
    }
    pages.sort_by_key(|(priority, _)| *priority);
    let mut seen = HashSet::new();
    let pages: Vec<_> = pages
        .into_iter()
        .map(|(_, url)| url)
        .filter(|url| seen.insert(url.clone()))
        .collect();
    if pages.is_empty() {
        return Err("This matchup has no stream link on TrucTiepNBA yet.".into());
    }
    Ok(pages)
}

fn playlist(document: &Document, page: &Url) -> Option<Url> {
    document
        .select("script:not([src])")
        .nodes()
        .iter()
        .find_map(|script| {
            let script = script.text();
            let capture = PLAYER.captures(&script)?;
            let media = page.join(&capture[1]).ok()?;
            (media.scheme() == "https"
                && media.username().is_empty()
                && media.password().is_none()
                && media.path().to_ascii_lowercase().ends_with(".m3u8"))
            .then_some(media)
        })
}

fn server_pages(document: &Document, page: &Url) -> Vec<Url> {
    links(document.select("#post-pagination a[href]"), page)
        .into_iter()
        .filter(|(label, _)| matches!(label.as_str(), "sv1" | "sv2" | "sv3"))
        .map(|(_, url)| url)
        .collect()
}

fn referrer(page: &Url, media: &Url, document: &Document, header: &str) -> String {
    let meta = document.select("meta[name='referrer' i][content]");
    let same_origin = page.origin() == media.origin();
    let mut full = page.clone();
    full.set_fragment(None);
    let origin = format!("{}/", page.origin().ascii_serialization());
    // All source pages and playlist candidates use HTTPS.
    let meta = meta.nodes().last().and_then(|node| node.attr("content"));
    for policy in meta
        .as_deref()
        .into_iter()
        .chain(header.split(',').rev())
        .map(str::trim)
    {
        match policy.to_ascii_lowercase().as_str() {
            "no-referrer" => return String::new(),
            "same-origin" if !same_origin => return String::new(),
            "same-origin" | "unsafe-url" | "no-referrer-when-downgrade" => return full.into(),
            "origin" | "strict-origin" => return origin,
            "origin-when-cross-origin" | "strict-origin-when-cross-origin" => break,
            _ => (),
        }
    }
    if same_origin {
        full.into()
    } else {
        origin
    }
}

struct SourcePage {
    url: Url,
    html: String,
    referrer_policy: String,
}

impl StreamResolver {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .https_only(true)
                .referer(false)
                .timeout(Duration::from_secs(5))
                .build()
                .expect("stream HTTP client"),
        }
    }

    async fn page(&self, url: Url, user_agent: &HeaderValue) -> Option<SourcePage> {
        let origin = url.origin();
        let response = self
            .client
            .get(url)
            .header(USER_AGENT, user_agent)
            .send()
            .await
            .ok()?;
        if !response.status().is_success() || response.url().origin() != origin {
            return None;
        }
        Some(SourcePage {
            url: response.url().clone(),
            referrer_policy: response
                .headers()
                .get("referrer-policy")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .into(),
            html: response.text().await.ok()?,
        })
    }

    async fn probe(
        &self,
        page: &SourcePage,
        game: &StreamGame,
        browser_agent: &HeaderValue,
    ) -> Option<PlaybackRequest> {
        let (url, referrer) = {
            let document = Document::from(page.html.as_str());
            let url = playlist(&document, &page.url)?;
            let referrer = referrer(&page.url, &url, &document, &page.referrer_policy);
            (url, referrer)
        };
        let mut request = self.client.get(url.clone());
        let user_agent = if referrer.is_empty() {
            request = request.header(USER_AGENT, browser_agent);
            game.user_agent.trim().to_owned()
        } else {
            request = request
                .header(REFERER, &referrer)
                .header(USER_AGENT, DEFAULT_USER_AGENT);
            String::new()
        };
        let mut response = request.send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let mut prefix = Vec::with_capacity(10);
        while prefix.len() < 10 {
            let Some(chunk) = response.chunk().await.ok()? else {
                break;
            };
            prefix.extend_from_slice(&chunk[..chunk.len().min(10 - prefix.len())]);
        }
        let prefix = prefix.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&prefix);
        prefix.starts_with(b"#EXTM3U").then(|| PlaybackRequest {
            game_id: game.game_id.clone(),
            url: url.into(),
            referrer,
            user_agent,
        })
    }

    async fn resolve(&self, game: StreamGame) -> Result<PlaybackRequest, String> {
        let browser_agent = HeaderValue::from_str(game.user_agent.trim())
            .map_err(|_| "The browser User-Agent is invalid.")?;
        let home = self
            .page(Url::parse(SOURCE).unwrap(), &browser_agent)
            .await
            .ok_or("Could not load the TrucTiepNBA schedule.")?;
        let mut visited = HashSet::new();
        for url in game_pages(&home.html, &home.url, &game)? {
            if !visited.insert(url.clone()) {
                continue;
            }
            let Some(page) = self.page(url, &browser_agent).await else {
                continue;
            };
            if let Some(request) = self.probe(&page, &game, &browser_agent).await {
                return Ok(request);
            }
            let alternates = server_pages(&Document::from(page.html.as_str()), &page.url);
            for alt in alternates {
                if !visited.insert(alt.clone()) {
                    continue;
                }
                if let Some(server) = self.page(alt, &browser_agent).await {
                    if let Some(request) = self.probe(&server, &game, &browser_agent).await {
                        return Ok(request);
                    }
                }
            }
        }
        Err("TrucTiepNBA has no playable playlist for this game right now.".into())
    }
}

#[tauri::command]
pub async fn resolve_game_stream(
    resolver: State<'_, StreamResolver>,
    game: StreamGame,
) -> Result<PlaybackRequest, String> {
    tokio::time::timeout(Duration::from_secs(35), resolver.resolve(game))
        .await
        .map_err(|_| "Timed out while looking for a stream on TrucTiepNBA.")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_both_teams_on_the_vietnam_date_and_orders_languages() {
        let base = Url::parse(SOURCE).unwrap();
        let game = StreamGame {
            game_id: "1".into(),
            date: "2026-11-29T21:00:00Z".into(),
            home: "Los Angeles Clippers".into(),
            away: "Golden State Warriors".into(),
            user_agent: "Browser".into(),
        };
        let html = r#"
            <div class="wp-block-group__inner-container">
                <h2 class="wp-block-heading">LA Clippers vs Golden State Warriors</h2>
                <p>29/11/2026</p>
                <div class="wp-block-buttons"><a href="/old/">TIẾNG ANH</a></div>
            </div>
            <div class="wp-block-group__inner-container">
                <h2 class="wp-block-heading"><strong>L.A. Clippers vs Golden State Warriors</strong> (D)</h2>
                <p>30/11/2026</p>
                <div class="wp-block-buttons">
                    <a href="/viet/">TIẾNG VIỆT</a>
                    <a href="/watch/">CLICK XEM</a>
                    <a href="/english/"><strong>TIẾNG&nbsp;ANH</strong></a>
                    <a href="https://other.example/english/">TIẾNG ANH</a>
                </div>
            </div>
            <div class="wp-block-group__inner-container">
                <h2 class="wp-block-heading">LA Clippers vs Sacramento Kings</h2>
                <p>30/11/2026</p>
                <div class="wp-block-buttons"><a href="/other-game/">TIẾNG ANH</a></div>
            </div>
        "#;
        let paths: Vec<_> = game_pages(html, &base, &game)
            .unwrap()
            .into_iter()
            .map(|page| page.path().to_owned())
            .collect();
        assert_eq!(paths, ["/english/", "/watch/", "/viet/"]);
    }

    #[test]
    fn reads_player_sources_and_backup_servers() {
        let page = Url::parse(SOURCE).unwrap().join("team/").unwrap();
        let main = r#"<script>_global.config = {file: "https://cdn.example/live.m3u8?token=123"};</script>
            <pagelinkselement id="post-pagination">
                <a href="/team/2/">SV2</a><a href="/team/3/">SV3</a>
            </pagelinkselement>"#;
        let main = Document::from(main);
        assert_eq!(playlist(&main, &page).unwrap().query(), Some("token=123"));
        assert_eq!(server_pages(&main, &page).len(), 2);
        let backup = r#"<script>var player = new Clappr.Player({source: "https://cdn.example/backup.m3u8"});</script>"#;
        assert_eq!(
            playlist(&Document::from(backup), &page).unwrap().path(),
            "/backup.m3u8"
        );
    }

    #[test]
    fn computes_referer_for_same_and_cross_origin_requests() {
        let page = Url::parse(SOURCE).unwrap().join("team/2/").unwrap();
        let same = page.join("live.m3u8").unwrap();
        let cross = Url::parse("https://cdn.example/live.m3u8").unwrap();
        let document = Document::from("");
        assert_eq!(referrer(&page, &same, &document, ""), page.as_str());
        assert_eq!(referrer(&page, &cross, &document, ""), SOURCE);
        assert_eq!(referrer(&page, &cross, &document, "same-origin"), "");
        assert_eq!(
            referrer(&page, &cross, &document, "unsafe-url"),
            page.as_str()
        );
        let document = Document::from(r#"<meta content="no-referrer" name="Referrer">"#);
        assert_eq!(referrer(&page, &cross, &document, "origin"), "");
    }
}
