use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::LazyLock;
use std::time::Duration;

use base64::prelude::*;
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, REFERER, USER_AGENT};
use reqwest::redirect::Policy;
use scraper::{Html, Selector};
use serde_json::Value;

use crate::models::{
    ChapterImagesResponse, ChapterItem, MangaDetailResponse, MangaListResponse, MangaSearchResult,
};

const BASE_URL: &str = "https://1668manga.com";
const MAX_IMAGE_BYTES: usize = 15 * 1024 * 1024; // 15 MB safety cap for Render 512MB tier

fn sel(pattern: &str) -> Selector {
    Selector::parse(pattern).expect("valid static CSS selector")
}

// Pre-compiled CSS selectors & regexes (compiled once at startup)
static SEL_TITLE: LazyLock<Selector> = LazyLock::new(|| sel("h1.entry-title"));
static SEL_ALT: LazyLock<Selector> = LazyLock::new(|| sel(".alternative, .seriestitle"));
static SEL_THUMB: LazyLock<Selector> = LazyLock::new(|| sel(".thumb img"));
static SEL_RATING_DETAIL: LazyLock<Selector> =
    LazyLock::new(|| sel(".num, [itemprop='ratingValue']"));
static SEL_SYNOPSIS: LazyLock<Selector> =
    LazyLock::new(|| sel(".entry-content[itemprop='description'], .entry-content"));
static SEL_GENRE: LazyLock<Selector> = LazyLock::new(|| sel(".mgen a, .genres-content a"));
static SEL_IMPTDT: LazyLock<Selector> = LazyLock::new(|| sel(".tsinfo .imptdt"));
static SEL_INNER: LazyLock<Selector> = LazyLock::new(|| sel("i, a, time"));
static SEL_CH_LI: LazyLock<Selector> = LazyLock::new(|| sel("#chapterlist li"));
static SEL_CH_NUM: LazyLock<Selector> = LazyLock::new(|| sel(".chapternum"));
static SEL_CH_DATE: LazyLock<Selector> = LazyLock::new(|| sel(".chapterdate"));

static SEL_BSX: LazyLock<Selector> = LazyLock::new(|| sel(".bsx"));
static SEL_A: LazyLock<Selector> = LazyLock::new(|| sel("a"));
static SEL_TT: LazyLock<Selector> = LazyLock::new(|| sel(".tt"));
static SEL_IMG: LazyLock<Selector> = LazyLock::new(|| sel("img"));
static SEL_EPXS: LazyLock<Selector> = LazyLock::new(|| sel(".epxs"));
static SEL_TYPE: LazyLock<Selector> = LazyLock::new(|| sel(".type"));
static SEL_NUMSCORE: LazyLock<Selector> = LazyLock::new(|| sel(".numscore"));
static SEL_NEXT: LazyLock<Selector> = LazyLock::new(|| sel(".r, a.next"));
static SEL_SCRIPT_SRC: LazyLock<Selector> = LazyLock::new(|| sel("script[src]"));
static SEL_READER_IMG: LazyLock<Selector> = LazyLock::new(|| sel("#readerarea img"));

static RE_NUM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\d+(?:\.\d+)?)").expect("valid regex"));
static RE_TS_READER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"ts_reader\.run\((.*?)\);").expect("valid regex"));
static RE_FEED_ITEM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<item>(.*?)</item>").expect("valid regex"));
static RE_FEED_TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<title>(.*?)</title>").expect("valid regex"));
static RE_FEED_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<link>(.*?)</link>").expect("valid regex"));
static RE_FEED_CAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"<category><!\[CDATA\[(.*?)\]\]></category>").expect("valid regex")
});
static RE_FEED_IMG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<img[^>]+src=["']([^"']+)["']"#).expect("valid regex"));
static RE_FEED_CLEAN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)-(?:ตอนที่|chapter)-\d+(?:\.\d+)?$").expect("valid regex"));

#[derive(Clone)]
pub struct MangaScraper {
    client: reqwest::Client,
    image_client: reqwest::Client,
}

fn is_disallowed_ipv4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_documentation()
        || v4.is_unspecified()
        || v4.is_multicast()
        || is_cgnat
}

fn is_disallowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped_v4) = v6.to_ipv4_mapped() {
                return is_disallowed_ipv4(mapped_v4);
            }
            let seg0 = v6.segments()[0];
            let is_ula = (seg0 & 0xfe00) == 0xfc00;
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_ula
                || is_link_local
        }
    }
}

/// Validates an external URL against SSRF risks: requires HTTP(S), optional host allowlist,
/// and verifies every DNS-resolved IP is publicly routable.
async fn validate_external_url(
    raw_url: &str,
    allowed_hosts: Option<&[&str]>,
) -> Result<url::Url, String> {
    let parsed = url::Url::parse(raw_url.trim()).map_err(|_| "URL ไม่ถูกต้อง".to_string())?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err("อนุญาตเฉพาะโปรโตคอล http/https เท่านั้น".to_string());
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| "ไม่พบชื่อโฮสต์ใน URL".to_string())?
        .to_ascii_lowercase();

    if host == "localhost" || host.ends_with(".local") || host.ends_with(".internal") {
        return Err("ไม่อนุญาตให้เรียกโฮสต์ภายในระบบ".to_string());
    }

    if let Some(allowlist) = allowed_hosts {
        let is_allowed = allowlist
            .iter()
            .any(|allowed| host == *allowed || host.ends_with(&format!(".{}", allowed)));
        if !is_allowed {
            return Err("โดเมนปลายทางไม่อยู่ในรายการที่อนุญาต".to_string());
        }
    }

    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_disallowed_ip(ip) {
            return Err("ไม่อนุญาตให้เชื่อมต่อ IP ภายในเครือข่าย".to_string());
        }
        return Ok(parsed);
    }

    let port = parsed.port_or_known_default().unwrap_or(443);
    let addrs = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|_| "ไม่สามารถค้นหาที่อยู่โฮสต์ปลายทางได้".to_string())?;

    let mut resolved_any = false;
    for addr in addrs {
        resolved_any = true;
        if is_disallowed_ip(addr.ip()) {
            return Err("ไม่อนุญาตให้เชื่อมต่อ IP ภายในเครือข่าย".to_string());
        }
    }

    if !resolved_any {
        return Err("ไม่พบ IP ปลายทาง".to_string());
    }

    Ok(parsed)
}

fn extract_text(el: scraper::ElementRef<'_>) -> String {
    el.text().collect::<Vec<_>>().join(" ").trim().to_string()
}

fn extract_title_case(val: &str) -> String {
    let trimmed = val.trim();
    let mut chars = trimmed.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

fn map_genre_to_id(genre: &str) -> String {
    let normalized = genre.trim().to_lowercase().replace('-', " ");
    let id = match normalized.as_str() {
        "action" => "3",
        "adult" => "60",
        "adventure" => "4",
        "comedy" => "5",
        "comic" => "1240",
        "demons" => "1241",
        "drama" => "6",
        "ecchi" => "56",
        "fantasy" => "7",
        "fight" => "1242",
        "game" => "1058",
        "god" => "1059",
        "harem" => "14",
        "historical" => "15",
        "horror" => "57",
        "hunters" => "1243",
        "isekai" => "778",
        "josei" => "194",
        "magic" => "1244",
        "manhua" => "384",
        "manhwa" => "299",
        "martial arts" => "12",
        "mature" => "16",
        "mecha" => "332",
        "modern" => "236",
        "mystery" => "26",
        "psychological" => "27",
        "reincarnation" => "1245",
        "revenge" => "394",
        "romance" => "17",
        "school life" => "24",
        "sci fi" | "scifi" => "18",
        "seinen" => "31",
        "shoujo" => "129",
        "shounen" => "8",
        "slice of life" => "46",
        "sports" => "124",
        "supernatural" => "9",
        "system" => "1060",
        "tragedy" => "53",
        _ => genre.trim(),
    };
    id.to_string()
}

impl MangaScraper {
    pub fn new() -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(
            USER_AGENT,
            HeaderValue::from_static(
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/132.0.0.0 Safari/537.36",
            ),
        );
        headers.insert(
            ACCEPT,
            HeaderValue::from_static(
                "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8",
            ),
        );
        headers.insert(
            ACCEPT_LANGUAGE,
            HeaderValue::from_static("th,en-US;q=0.9,en;q=0.8"),
        );
        headers.insert(REFERER, HeaderValue::from_static("https://1668manga.com/"));

        let client = reqwest::Client::builder()
            .http1_only()
            .default_headers(headers.clone())
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_default();

        // Image proxy disables redirects so validated public URLs cannot 302 into internal hosts
        let image_client = reqwest::Client::builder()
            .http1_only()
            .default_headers(headers)
            .redirect(Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_default();

        Self {
            client,
            image_client,
        }
    }

    pub fn normalize_slug(&self, slug_or_url: &str) -> String {
        let trimmed = slug_or_url.trim();
        let decoded = urlencoding::decode(trimmed).unwrap_or(std::borrow::Cow::Borrowed(trimmed));
        let trimmed_str = decoded.trim();

        if trimmed_str.contains("1668manga.com") {
            if let Ok(parsed) = url::Url::parse(trimmed_str) {
                let segments: Vec<&str> = parsed
                    .path_segments()
                    .map(|c| c.collect())
                    .unwrap_or_default();
                if let Some(pos) = segments.iter().position(|&s| s == "manga") {
                    if pos + 1 < segments.len() && !segments[pos + 1].is_empty() {
                        return segments[pos + 1].to_string();
                    }
                }
                if let Some(last) = segments.iter().rev().find(|s| !s.is_empty()) {
                    return last.to_string();
                }
            }
        }

        trimmed_str.trim_matches('/').to_string()
    }

    fn parse_manga_cards(
        &self,
        document: &Html,
        fallback_type: Option<&str>,
    ) -> Vec<MangaSearchResult> {
        let mut results = Vec::new();
        let mut seen_urls = HashSet::new();

        for item in document.select(&SEL_BSX) {
            let Some(a) = item.select(&SEL_A).next() else {
                continue;
            };
            let manga_url = a.value().attr("href").unwrap_or_default().to_string();
            if manga_url.is_empty() || !seen_urls.insert(manga_url.clone()) {
                continue;
            }

            let title = item
                .select(&SEL_TT)
                .next()
                .map(extract_text)
                .unwrap_or_else(|| a.value().attr("title").unwrap_or_default().to_string());

            let thumbnail = item
                .select(&SEL_IMG)
                .next()
                .and_then(|el| el.value().attr("src").or_else(|| el.value().attr("data-src")))
                .unwrap_or_default()
                .to_string();

            let latest_chapter = item
                .select(&SEL_EPXS)
                .next()
                .map(extract_text)
                .unwrap_or_default();

            let mut manga_type_val = item
                .select(&SEL_TYPE)
                .next()
                .map(extract_text)
                .unwrap_or_default();

            if manga_type_val.is_empty() {
                if let Some(t) = fallback_type {
                    if !t.trim().is_empty() {
                        manga_type_val = extract_title_case(t);
                    }
                }
            }

            let rating = item
                .select(&SEL_NUMSCORE)
                .next()
                .map(extract_text)
                .unwrap_or_default();

            let slug = self.normalize_slug(&manga_url);

            results.push(MangaSearchResult {
                title,
                slug,
                url: manga_url,
                thumbnail,
                latest_chapter,
                manga_type: manga_type_val,
                rating,
            });
        }

        results
    }

    async fn fetch_html(&self, url: &str) -> Result<String, String> {
        validate_external_url(url, Some(&["1668manga.com"])).await?;
        let curl_cmd = if cfg!(windows) { "curl.exe" } else { "curl" };

        // 1. Direct curl
        let output = tokio::process::Command::new(curl_cmd)
            .args([
                "-4",
                "--http1.1",
                "-s",
                "-L",
                "--max-time",
                "12",
                "--compressed",
                "-A",
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/132.0.0.0 Safari/537.36",
                "-H",
                "Accept: text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8",
                "-H",
                "Accept-Language: th-TH,th;q=0.9,en-US;q=0.8,en;q=0.7",
                url,
            ])
            .output()
            .await;

        if let Ok(out) = output {
            let text = String::from_utf8_lossy(&out.stdout).to_string();
            if out.status.success()
                && !text.is_empty()
                && !text.contains("Just a moment...")
                && !text.contains("<title>403 Forbidden</title>")
                && !text.contains("<title>Access denied</title>")
            {
                return Ok(text);
            }
        }

        // 2. Cloudflare Relay via Jina Reader
        let jina_url = format!("https://r.jina.ai/{}", url);
        let jina_output = tokio::process::Command::new(curl_cmd)
            .args([
                "-s",
                "-L",
                "--max-time",
                "15",
                "-H",
                "X-Return-Format: html",
                "-A",
                "Mozilla/5.0",
                &jina_url,
            ])
            .output()
            .await;

        if let Ok(out) = jina_output {
            let text = String::from_utf8_lossy(&out.stdout).to_string();
            if out.status.success() && !text.is_empty() && !text.contains("Just a moment...") {
                return Ok(text);
            }
        }

        // 3. Fallback to reqwest
        let resp = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| format!("ไม่สามารถเชื่อมต่อปลายทางได้: {}", e))?;

        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err("ไม่พบข้อมูล (404 Not Found)".to_string());
        }
        if !status.is_success() {
            return Err(format!("เกิดข้อผิดพลาดในการโหลดเว็บ ({})", status));
        }

        resp.text()
            .await
            .map_err(|e| format!("ไม่สามารถอ่านข้อมูลตอบกลับได้: {}", e))
    }

    pub async fn get_manga_detail(&self, slug_or_url: &str) -> Result<MangaDetailResponse, String> {
        let slug = self.normalize_slug(slug_or_url);
        let encoded_slug = urlencoding::encode(&slug);
        let url = format!("{}/manga/{}/", BASE_URL, encoded_slug);

        let html_content = self.fetch_html(&url).await?;
        let document = Html::parse_document(&html_content);

        let title = document
            .select(&SEL_TITLE)
            .next()
            .map(extract_text)
            .unwrap_or_else(|| slug.clone());

        let alternative_title = document
            .select(&SEL_ALT)
            .next()
            .map(extract_text)
            .unwrap_or_default();

        let thumbnail = document
            .select(&SEL_THUMB)
            .next()
            .and_then(|el| el.value().attr("src").or_else(|| el.value().attr("data-src")))
            .unwrap_or_default()
            .to_string();

        let rating = document
            .select(&SEL_RATING_DETAIL)
            .next()
            .map(extract_text)
            .unwrap_or_default();

        let synopsis = document
            .select(&SEL_SYNOPSIS)
            .next()
            .map(extract_text)
            .unwrap_or_default();

        let genres: Vec<String> = document
            .select(&SEL_GENRE)
            .map(extract_text)
            .filter(|s| !s.is_empty())
            .collect();

        let mut status = String::new();
        let mut manga_type = String::new();
        let mut author = String::new();
        let mut artist = String::new();
        let mut released = String::new();
        let mut serialization = String::new();
        let mut updated_at = String::new();

        for item in document.select(&SEL_IMPTDT) {
            let full_text = item.text().collect::<Vec<_>>().join(" ");
            let val = item
                .select(&SEL_INNER)
                .next()
                .map(extract_text)
                .unwrap_or_default();

            if full_text.contains("สถานะ") {
                status = val;
            } else if full_text.contains("ประเภท") {
                manga_type = val;
            } else if full_text.contains("ผู้เขียน") {
                author = val;
            } else if full_text.contains("Artist") {
                artist = val;
            } else if full_text.contains("Released") {
                released = val;
            } else if full_text.contains("Serialization") {
                serialization = val;
            } else if full_text.contains("อัพเดทเมื่อ") {
                updated_at = val;
            }
        }

        let mut chapters = Vec::new();
        for li in document.select(&SEL_CH_LI) {
            let Some(a) = li.select(&SEL_A).next() else {
                continue;
            };
            let c_url = a.value().attr("href").unwrap_or_default().to_string();
            let c_title = li
                .select(&SEL_CH_NUM)
                .next()
                .map(extract_text)
                .unwrap_or_else(|| extract_text(a));
            let c_date = li
                .select(&SEL_CH_DATE)
                .next()
                .map(extract_text)
                .unwrap_or_default();

            let mut num = li.value().attr("data-num").unwrap_or_default().to_string();
            if num.is_empty() {
                if let Some(m) = RE_NUM.captures(&c_title).and_then(|c| c.get(1)) {
                    num = m.as_str().to_string();
                }
            }

            chapters.push(ChapterItem {
                chapter_number: num,
                title: c_title,
                url: c_url,
                date: c_date,
            });
        }

        let total_chapters = chapters.len();

        Ok(MangaDetailResponse {
            title,
            alternative_title,
            slug,
            url,
            thumbnail,
            rating,
            synopsis,
            genres,
            status,
            manga_type,
            author,
            artist,
            released,
            serialization,
            updated_at,
            total_chapters,
            chapters,
        })
    }

    pub async fn search(&self, query: &str) -> Result<Vec<MangaSearchResult>, String> {
        let encoded_q = urlencoding::encode(query.trim());
        let url = format!("{}/?s={}", BASE_URL, encoded_q);

        let html_content = self.fetch_html(&url).await?;
        let document = Html::parse_document(&html_content);

        Ok(self.parse_manga_cards(&document, None))
    }

    pub async fn get_from_feed(&self) -> Result<Vec<MangaSearchResult>, String> {
        let feed_url = format!("{}/feed/", BASE_URL);
        let xml_text = self.fetch_html(&feed_url).await?;

        let mut items = Vec::new();
        let mut seen = HashSet::new();

        let cap_first = |re: &Regex, hay: &str| -> String {
            re.captures(hay)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().to_string())
                .unwrap_or_default()
        };

        for cap in RE_FEED_ITEM.captures_iter(&xml_text) {
            let item_str = &cap[1];
            let raw_title = cap_first(&RE_FEED_TITLE, item_str);
            let link = cap_first(&RE_FEED_LINK, item_str);
            let cat = cap_first(&RE_FEED_CAT, item_str);
            let img = cap_first(&RE_FEED_IMG, item_str);

            let manga_title = if !cat.is_empty() { cat } else { raw_title.clone() };
            if !seen.insert(manga_title.clone()) {
                continue;
            }

            let raw_slug = self.normalize_slug(&link);
            let slug = RE_FEED_CLEAN.replace(&raw_slug, "").to_string();
            let manga_url = format!("{}/manga/{}/", BASE_URL, slug);

            items.push(MangaSearchResult {
                title: manga_title,
                slug,
                url: manga_url,
                thumbnail: img,
                latest_chapter: raw_title,
                manga_type: "Manga".to_string(),
                rating: "9.0".to_string(),
            });
        }

        Ok(items)
    }

    pub async fn list_mangas(
        &self,
        page: u32,
        order: &str,
        manga_type: Option<&str>,
        genre: Option<&str>,
    ) -> Result<MangaListResponse, String> {
        let mut url = format!(
            "{}/manga/?page={}&order={}",
            BASE_URL,
            page,
            urlencoding::encode(order.trim())
        );
        if let Some(t) = manga_type.map(str::trim).filter(|t| !t.is_empty()) {
            url.push_str(&format!("&type={}", urlencoding::encode(t)));
        }
        if let Some(g) = genre.map(str::trim).filter(|g| !g.is_empty()) {
            let genre_id = map_genre_to_id(g);
            url.push_str(&format!("&genre%5B%5D={}", urlencoding::encode(&genre_id)));
        }

        let mut results = Vec::new();
        let mut has_next_page = false;

        if let Ok(html_content) = self.fetch_html(&url).await {
            let document = Html::parse_document(&html_content);
            results = self.parse_manga_cards(&document, manga_type);
            has_next_page = document.select(&SEL_NEXT).next().is_some();
        }

        // If results empty on first page and no filters applied, fall back to RSS feed
        if results.is_empty() && page == 1 && manga_type.is_none() && genre.is_none() {
            if let Ok(feed_items) = self.get_from_feed().await {
                if !feed_items.is_empty() {
                    let count = feed_items.len();
                    return Ok(MangaListResponse {
                        page,
                        order: order.to_string(),
                        count,
                        has_next_page: false,
                        results: feed_items,
                    });
                }
            }
        }

        if results.is_empty() && page > 1 {
            return Err("ไม่สามารถโหลดรายการมังงะได้".to_string());
        }

        let count = results.len();
        Ok(MangaListResponse {
            page,
            order: order.to_string(),
            count,
            has_next_page,
            results,
        })
    }

    pub async fn get_chapter_images(
        &self,
        chapter_url_or_slug: &str,
    ) -> Result<ChapterImagesResponse, String> {
        let trimmed = chapter_url_or_slug.trim();
        let url = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            validate_external_url(trimmed, Some(&["1668manga.com"])).await?;
            trimmed.to_string()
        } else {
            format!("{}/{}/", BASE_URL, trimmed.trim_matches('/'))
        };

        let html_content = self.fetch_html(&url).await?;
        let document = Html::parse_document(&html_content);

        // 1. Search for base64 ts_reader script
        let mut images = Vec::new();
        for script in document.select(&SEL_SCRIPT_SRC) {
            let Some(b64_part) = script
                .value()
                .attr("src")
                .and_then(|s| s.strip_prefix("data:text/javascript;base64,"))
            else {
                continue;
            };
            let Ok(decoded_bytes) = BASE64_STANDARD.decode(b64_part) else {
                continue;
            };
            let decoded_str = String::from_utf8_lossy(&decoded_bytes);
            let Some(json_str) = RE_TS_READER
                .captures(&decoded_str)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str())
            else {
                continue;
            };
            let Ok(val) = serde_json::from_str::<Value>(json_str) else {
                continue;
            };

            let extracted: Vec<String> = val
                .get("sources")
                .and_then(|s| s.as_array())
                .and_then(|s| s.first())
                .and_then(|src| src.get("images"))
                .and_then(|imgs| imgs.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();

            if !extracted.is_empty() {
                images = extracted;
                break;
            }
        }

        // 2. Fallback to #readerarea img
        if images.is_empty() {
            images = document
                .select(&SEL_READER_IMG)
                .filter_map(|img| {
                    img.value()
                        .attr("src")
                        .or_else(|| img.value().attr("data-src"))
                        .map(str::to_string)
                })
                .collect();
        }

        let title = document
            .select(&SEL_TITLE)
            .next()
            .map(extract_text)
            .unwrap_or_default();

        let total_images = images.len();

        Ok(ChapterImagesResponse {
            title,
            url,
            total_images,
            images,
        })
    }

    pub async fn fetch_image_bytes(&self, url: &str) -> Result<(bytes::Bytes, String), String> {
        let validated = validate_external_url(url, None).await?;

        let resp = self
            .image_client
            .get(validated)
            .header(REFERER, "")
            .send()
            .await
            .map_err(|_| "ไม่สามารถดาวน์โหลดรูปภาพได้".to_string())?;

        if !resp.status().is_success() {
            return Err(format!("Image fetch status: {}", resp.status()));
        }

        if let Some(len) = resp.content_length() {
            if len as usize > MAX_IMAGE_BYTES {
                return Err("ขนาดไฟล์ภาพใหญ่เกินขีดจำกัดที่กำหนด".to_string());
            }
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("image/jpeg")
            .to_string();

        if !content_type.to_ascii_lowercase().starts_with("image/") {
            return Err("ไฟล์ปลายทางไม่ใช่รูปภาพที่ถูกต้อง".to_string());
        }

        let bytes = resp
            .bytes()
            .await
            .map_err(|_| "ไม่สามารถอ่านข้อมูลรูปภาพได้".to_string())?;

        if bytes.len() > MAX_IMAGE_BYTES {
            return Err("ขนาดไฟล์ภาพใหญ่เกินขีดจำกัดที่กำหนด".to_string());
        }

        Ok((bytes, content_type))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    #[test]
    fn blocks_private_and_metadata_ips() {
        assert!(is_disallowed_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(is_disallowed_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
        assert!(is_disallowed_ip(IpAddr::V4(Ipv4Addr::new(172, 16, 5, 4))));
        assert!(is_disallowed_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))));
        assert!(is_disallowed_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))));
        assert!(is_disallowed_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(is_disallowed_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(is_disallowed_ip(IpAddr::V6(
            "::ffff:127.0.0.1".parse().unwrap()
        )));
        assert!(!is_disallowed_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
    }

    #[tokio::test]
    async fn rejects_ssrf_schemes_and_disallowed_hosts() {
        assert!(validate_external_url("file:///etc/passwd", None).await.is_err());
        assert!(validate_external_url("http://127.0.0.1:8000/health", None).await.is_err());
        assert!(validate_external_url("http://169.254.169.254/latest/meta-data/", None).await.is_err());
        assert!(validate_external_url("http://localhost:8000/", None).await.is_err());
        assert!(validate_external_url("https://evil.example.com/ch1", Some(&["1668manga.com"])).await.is_err());
    }

    #[test]
    fn normalizes_slug_and_genres() {
        let s = MangaScraper::new();
        assert_eq!(s.normalize_slug("https://1668manga.com/manga/magic-emperor/"), "magic-emperor");
        assert_eq!(map_genre_to_id("martial-arts"), "12");
        assert_eq!(map_genre_to_id("action"), "3");
    }
}

