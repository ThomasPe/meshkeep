//! Loading a model's web page (META-7, stage 2). Behind `NetworkSettings::fetch_model_pages`,
//! off by default and named in the privacy policy. One request per page, capped, never
//! automatic. The page is read for the metadata every big platform publishes anyway:
//! JSON-LD, OpenGraph, `<meta>` tags, Creative Commons links and the site's own profile
//! links. Everything comes back as a suggestion the user applies or not.

use crate::error::{EngineError, Result};
use crate::hints::{self, MODEL_HOSTS};
use serde::Serialize;
use std::io::Read;
use std::time::Duration;

/// What a page said about its model; empty fields were not found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parsed {
    pub title: Option<String>,
    pub creator: Option<String>,
    pub license: Option<String>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub image: Option<String>,
    pub site: String,
}

/// A page's metadata shaped like an AI suggestion, so the same dialog shows both.
#[derive(Debug, Clone, Serialize)]
pub struct PageSuggestion {
    pub title: Option<String>,
    pub creator: Option<String>,
    pub license: Option<String>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub new_tags: Vec<String>,
    /// The page's cover picture, when it names one that may be downloaded (`image_allowed`).
    pub image: Option<String>,
    pub url: String,
    pub site: String,
    pub cached: bool,
}

/// Outcome of warming the page cache for many projects.
#[derive(Debug, Clone, Serialize, Default)]
pub struct EnrichReport {
    pub fetched: u32,
    pub cached: u32,
    pub no_link: u32,
    pub failed: Vec<crate::engine::BatchFailure>,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct EnrichProgress {
    pub done: u32,
    pub total: u32,
}

// Next.js pages carry their data in a script near the end of the body (a Thangs model page
// is about 0.9 MB), so the cap has to leave room for it.
const MAX_BODY: u64 = 4 << 20;
const USER_AGENT: &str = concat!(
    "Mozilla/5.0 (compatible; Meshkeep/",
    env!("CARGO_PKG_VERSION"),
    "; +https://meshkeep.app)"
);

pub fn host_of(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let host = rest.split(['/', '?', '#']).next()?.trim_start_matches("www.").to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// Only the platforms the hints know; anything else is refused before a request is made.
pub fn host_allowed(url: &str) -> bool {
    host_of(url).is_some_and(|h| MODEL_HOSTS.iter().any(|m| h == *m || h.ends_with(&format!(".{m}"))))
}

fn client(timeout: Duration, follow: fn(&str) -> bool) -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(timeout)
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::custom(move |a| {
            if a.previous().len() >= 5 {
                return a.error("too many redirects");
            }
            if follow(a.url().as_str()) {
                a.follow()
            } else {
                a.error("redirect leaves the allowed hosts")
            }
        }))
        .build()
        .map_err(|e| EngineError::PageFetch(e.to_string()))
}

/// One GET, at most `max` bytes of body. A longer body is cut there (`cut`, for a page whose
/// metadata sits near the top) or refused (a picture cut short is a broken picture).
fn get(client: &reqwest::blocking::Client, url: &str, accept: &str, max: u64, cut: bool) -> Result<Vec<u8>> {
    let resp = client
        .get(url)
        .header("Accept", accept)
        .header("Accept-Language", "en")
        .send()
        .map_err(|e| EngineError::PageFetch(e.to_string()))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(EngineError::PageFetch(format!("{url}: HTTP {status}")));
    }
    let mut body = Vec::new();
    resp.take(max + 1)
        .read_to_end(&mut body)
        .map_err(|e| EngineError::PageFetch(e.to_string()))?;
    if body.len() as u64 > max {
        if !cut {
            return Err(EngineError::PageFetch(format!("{url}: larger than {} MiB", max >> 20)));
        }
        body.truncate(max as usize);
    }
    Ok(body)
}

/// GETs the page (HTML only, at most 4 MiB, 15 s), following redirects within the allowed hosts.
pub fn fetch_html(url: &str) -> Result<String> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err(EngineError::PageFetch(format!("not a web link: {url}")));
    }
    if !host_allowed(url) {
        return Err(EngineError::PageFetch(format!(
            "{} is not a supported model site",
            host_of(url).unwrap_or_default()
        )));
    }
    let body = get(
        &client(Duration::from_secs(15), host_allowed)?,
        url,
        "text/html,application/xhtml+xml",
        MAX_BODY,
        true,
    )?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

const MAX_IMAGE: u64 = 16 << 20;

/// The host of an https picture link, lower-cased and without a trailing dot; `None` for
/// anything that is not a plain `https://name.tld/...` link.
fn image_host(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains(['@', '[', '\\', '%']) {
        return None;
    }
    let host = authority.split(':').next().unwrap_or("").trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// A cover picture is fetched from wherever the page says it lives (a CDN, usually), so the
/// model-site list does not apply. What does: https only and a public host name. The last
/// label has to be a real top-level domain, which rules out every way of writing an IP
/// address (`127.0.0.1`, `0x7f.1`, `2130706433`) and the names of a home or company network.
pub fn image_allowed(url: &str) -> bool {
    let Some(host) = image_host(url) else { return false };
    let Some((_, tld)) = host.rsplit_once('.') else { return false };
    let named = tld.len() >= 2 && (tld.chars().all(|c| c.is_ascii_alphabetic()) || tld.starts_with("xn--"));
    named
        && !matches!(
            tld,
            "local" | "localhost" | "internal" | "lan" | "home" | "corp" | "intranet" | "private" | "test" | "invalid" | "arpa"
        )
}

/// An address on the public internet: not this machine, not the local network.
pub fn is_public_ip(ip: std::net::IpAddr) -> bool {
    use std::net::IpAddr;
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            let shared = o[0] == 100 && (64..128).contains(&o[1]); // 100.64.0.0/10, carrier-grade NAT
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || shared)
        }
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_public_ip(IpAddr::V4(v4)),
            None => {
                let first = v6.segments()[0];
                let unique_local = first & 0xfe00 == 0xfc00;
                let link_local = first & 0xffc0 == 0xfe80;
                !(v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() || unique_local || link_local)
            }
        },
    }
}

/// `image_allowed`, and the name does not resolve to this machine or the local network (a
/// public-looking name can point anywhere). A name that does not resolve here is left to
/// the request: behind a proxy only the proxy can look it up.
fn image_reachable(url: &str) -> bool {
    use std::net::ToSocketAddrs;
    if !image_allowed(url) {
        return false;
    }
    let Some(host) = image_host(url) else { return false };
    match (host.as_str(), 443).to_socket_addrs() {
        Ok(addrs) => addrs.into_iter().all(|a| is_public_ip(a.ip())),
        Err(_) => true,
    }
}

/// The file extension for picture bytes, told from their first bytes; `None` for anything
/// that is not a JPEG, PNG or WebP (an HTML error page, an SVG, ...).
pub fn image_kind(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.len() > 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

/// GETs a cover picture (at most 16 MiB, 20 s). Redirects are followed under the same rule
/// as the first URL.
pub fn fetch_image(url: &str) -> Result<Vec<u8>> {
    if !image_reachable(url) {
        return Err(EngineError::PageFetch(format!("{url}: not a picture link the app loads")));
    }
    get(
        &client(Duration::from_secs(20), image_reachable)?,
        url,
        "image/webp,image/png,image/jpeg",
        MAX_IMAGE,
        false,
    )
}

/// What `cover_bytes` brings back: the picture, and the page when it had to be read (again).
pub struct Cover {
    pub bytes: Vec<u8>,
    pub page: Option<Parsed>,
}

/// The cover picture of a model page. `known` is the picture link of a page read earlier
/// this session; such a link can have expired (signed CDN links do), so when it fails the
/// page is read again and its current link is used. Network access goes through the two
/// functions so tests can stand in for it.
pub fn cover_bytes(
    page_url: &str,
    known: Option<&str>,
    fetch_page: impl Fn(&str) -> Result<String>,
    fetch_picture: impl Fn(&str) -> Result<Vec<u8>>,
) -> Result<Cover> {
    if let Some(bytes) = known.and_then(|u| fetch_picture(u).ok()).filter(|b| image_kind(b).is_some()) {
        return Ok(Cover { bytes, page: None });
    }
    let page = parse(page_url, &fetch_page(page_url)?);
    let image = page
        .image
        .clone()
        .filter(|u| image_allowed(u))
        .ok_or_else(|| EngineError::PageFetch(format!("{page_url} names no picture")))?;
    let bytes = fetch_picture(&image)?;
    if image_kind(&bytes).is_none() {
        return Err(EngineError::PageFetch(format!("{image} is not a JPEG, PNG or WebP picture")));
    }
    Ok(Cover { bytes, page: Some(page) })
}

/// `cover_bytes` over the network.
pub fn download_cover(page_url: &str, known: Option<&str>) -> Result<Cover> {
    cover_bytes(page_url, known, fetch_html, fetch_image)
}

/// Pure extraction, so it can be tested on saved pages.
pub fn parse(url: &str, html: &str) -> Parsed {
    let site = host_of(url).unwrap_or_default();
    let mut p = Parsed {
        site: site.clone(),
        ..Default::default()
    };
    // 1. JSON-LD: the most explicit source where present
    for block in script_blocks(html, "application/ld+json") {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&block) {
            walk_ld(&v, &mut p);
        }
    }
    // 1b. Next.js pages (Thangs, MakerWorld) embed their data as JSON
    if let Some(v) = next_data(html) {
        if site.ends_with("thangs.com") {
            thangs_from_next(&v, &mut p);
        } else if site.ends_with("makerworld.com") {
            makerworld_from_next(&v, &mut p);
        }
    }
    // 2. OpenGraph / meta tags
    let og = |prop: &str| meta(html, "property", prop).or_else(|| meta(html, "name", prop));
    if p.title.is_none() {
        p.title = og("og:title")
            .or_else(|| tag_text(html, "title"))
            .map(|t| strip_site_suffix(&t, &site));
    }
    if p.description.is_none() {
        p.description = og("og:description").or_else(|| meta(html, "name", "description"));
    }
    if p.image.is_none() {
        p.image = og("og:image");
    }
    if p.creator.is_none() {
        p.creator = meta(html, "name", "author").filter(|a| plausible(a));
    }
    if p.tags.is_empty() {
        if let Some(k) = meta(html, "name", "keywords") {
            p.tags = split_tags(&k);
        }
    }
    // 3. license: a Creative Commons link or wording anywhere in the page
    if p.license.is_none() {
        p.license = cc_link(html)
            .and_then(|l| hints::normalize_license(&l))
            .or_else(|| license_phrase(html));
    }
    // 4. site conventions
    if p.creator.is_none() {
        p.creator = site_creator(&site, html, p.title.as_deref());
    }
    if let Some(t) = p.title.as_deref() {
        // "Classic Crystal Dragon - 3D model by Cinderwing3D on Thangs"
        let t = t.strip_suffix(" on Thangs").unwrap_or(t).replace(" - 3D model by ", " by ");
        // "Baby Rose by Cinderwing3D" (Thingiverse, Thangs, MakerWorld titles) -> title + creator
        if let Some(i) = t.rfind(" by ") {
            let (name, who) = (t[..i].trim(), t[i + 4..].trim());
            if plausible(who) && !name.is_empty() {
                if p.creator.is_none() {
                    p.creator = Some(who.to_string());
                }
                p.title = Some(name.to_string());
            }
        } else if t != p.title.as_deref().unwrap_or("") {
            p.title = Some(t);
        }
    }
    p.title = p.title.map(|t| decode(t.trim())).filter(|t| !t.is_empty());
    p.description = p
        .description
        .map(|d| decode(d.trim()))
        .filter(|d| !d.is_empty())
        .map(|d| clip(&d, 1000));
    p.creator = p.creator.map(|c| decode(c.trim())).filter(|c| plausible(c));
    p.tags = p
        .tags
        .into_iter()
        .map(|t| decode(&t).trim().to_lowercase())
        .filter(|t| t.len() >= 2 && t.len() <= 40)
        .collect::<Vec<_>>();
    p.tags.dedup();
    p
}

fn walk_ld(v: &serde_json::Value, p: &mut Parsed) {
    match v {
        serde_json::Value::Array(items) => items.iter().for_each(|i| walk_ld(i, p)),
        serde_json::Value::Object(o) => {
            if let Some(g) = o.get("@graph") {
                walk_ld(g, p);
            }
            let ty = o.get("@type").and_then(|t| t.as_str()).unwrap_or("");
            let relevant = matches!(
                ty,
                "Product" | "CreativeWork" | "3DModel" | "ImageObject" | "WebPage" | "Article" | "Thing" | "VisualArtwork" | "Dataset"
            ) || o.contains_key("author");
            if !relevant {
                return;
            }
            if p.title.is_none() {
                p.title = o.get("name").and_then(|x| x.as_str()).map(String::from);
            }
            if p.description.is_none() {
                p.description = o.get("description").and_then(|x| x.as_str()).map(String::from);
            }
            if p.creator.is_none() {
                p.creator = ["author", "creator", "brand"].iter().find_map(|k| person_name(o.get(*k)?));
            }
            if p.license.is_none() {
                p.license = o.get("license").and_then(|l| l.as_str()).and_then(hints::normalize_license);
            }
            if p.tags.is_empty() {
                p.tags = match o.get("keywords") {
                    Some(serde_json::Value::String(s)) => split_tags(s),
                    Some(serde_json::Value::Array(a)) => a.iter().filter_map(|x| x.as_str()).map(String::from).collect(),
                    _ => Vec::new(),
                };
            }
            if p.image.is_none() {
                p.image = match o.get("image") {
                    Some(serde_json::Value::String(s)) => Some(s.clone()),
                    Some(serde_json::Value::Array(a)) => a.first().and_then(|x| {
                        x.as_str()
                            .map(String::from)
                            .or_else(|| x.get("url").and_then(|u| u.as_str()).map(String::from))
                    }),
                    Some(serde_json::Value::Object(m)) => m.get("url").and_then(|u| u.as_str()).map(String::from),
                    _ => None,
                };
            }
        }
        _ => {}
    }
}

/// `<script id="__NEXT_DATA__" type="application/json">…</script>`.
fn next_data(html: &str) -> Option<serde_json::Value> {
    let i = html.find("id=\"__NEXT_DATA__\"")?;
    let start = i + html[i..].find('>')? + 1;
    let end = start + html[start..].find("</script>")?;
    serde_json::from_str(html[start..end].trim()).ok()
}

fn str_at<'a>(v: &'a serde_json::Value, path: &[&str]) -> Option<&'a str> {
    let mut cur = v;
    for k in path {
        cur = cur.get(*k)?;
    }
    cur.as_str()
}

fn tags_of(v: Option<&serde_json::Value>) -> Vec<String> {
    match v {
        Some(serde_json::Value::Array(a)) => a
            .iter()
            .filter_map(|x| {
                x.as_str()
                    .map(String::from)
                    .or_else(|| x.get("name").and_then(|n| n.as_str()).map(String::from))
            })
            .collect(),
        Some(serde_json::Value::String(s)) => split_tags(s),
        _ => Vec::new(),
    }
}

/// Thangs: `props.pageProps.initialState.model.data` (verified on a live page). The license
/// field holds either a Creative Commons wording or the designer's own terms file; only the
/// former maps to a license id.
fn thangs_from_next(v: &serde_json::Value, p: &mut Parsed) {
    let Some(data) = v.pointer("/props/pageProps/initialState/model/data") else {
        return;
    };
    if p.title.is_none() {
        p.title = str_at(data, &["name"]).map(String::from);
    }
    if p.description.is_none() {
        p.description = str_at(data, &["description"]).map(String::from);
    }
    if p.creator.is_none() {
        p.creator = str_at(data, &["owner", "username"]).map(String::from);
    }
    if p.license.is_none() {
        p.license = str_at(data, &["license"]).and_then(hints::normalize_license);
    }
    if p.tags.is_empty() {
        p.tags = tags_of(data.get("tags"));
    }
    if p.image.is_none() {
        p.image = str_at(data, &["image"]).map(String::from);
    }
}

/// MakerWorld: the design object carries `designCreator`, `title`, `summary`, `license`
/// (bare codes such as "BY-NC-SA" or "Standard Digital File License") and `tags`. Its
/// position inside the Next.js data is not fixed, so the first object with a `designCreator`
/// is taken. Built from the documented structure; the live page could not be checked.
fn makerworld_from_next(v: &serde_json::Value, p: &mut Parsed) {
    fn find_design(v: &serde_json::Value) -> Option<&serde_json::Value> {
        match v {
            serde_json::Value::Object(o) => {
                if o.contains_key("designCreator") && (o.contains_key("title") || o.contains_key("name")) {
                    return Some(v);
                }
                o.values().find_map(find_design)
            }
            serde_json::Value::Array(a) => a.iter().find_map(find_design),
            _ => None,
        }
    }
    let Some(d) = find_design(v) else { return };
    if p.title.is_none() {
        p.title = str_at(d, &["title"]).or_else(|| str_at(d, &["name"])).map(String::from);
    }
    if p.description.is_none() {
        p.description = str_at(d, &["summary"]).or_else(|| str_at(d, &["description"])).map(String::from);
    }
    if p.creator.is_none() {
        p.creator = str_at(d, &["designCreator", "name"])
            .or_else(|| str_at(d, &["designCreator", "username"]))
            .map(String::from);
    }
    if p.license.is_none() {
        p.license = str_at(d, &["license"]).and_then(hints::normalize_license);
    }
    if p.tags.is_empty() {
        p.tags = tags_of(d.get("tags"));
    }
    if p.image.is_none() {
        p.image = str_at(d, &["cover"]).or_else(|| str_at(d, &["coverUrl"])).map(String::from);
    }
}

fn person_name(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(a) => a.iter().find_map(person_name),
        serde_json::Value::Object(o) => o.get("name").and_then(|n| n.as_str()).map(String::from),
        _ => None,
    }
}

fn site_creator(site: &str, html: &str, _title: Option<&str>) -> Option<String> {
    if site.ends_with("printables.com") {
        // profile links look like href="/@Cinderwing3D_1104478"
        for (i, _) in html.match_indices("href=\"/@") {
            let s = &html[i + 8..];
            let end = s.find(['"', '/', '?']).unwrap_or(s.len());
            if let Some(c) = hints::creator_from_url(&format!("https://www.printables.com/@{}", &s[..end])) {
                return Some(c);
            }
        }
    } else if site.ends_with("thingiverse.com") {
        for (i, _) in html.match_indices("thingiverse.com/") {
            let s = &html[i + 16..];
            let end = s.find(['"', '\'', ' ', '<']).unwrap_or(s.len());
            if let Some(c) = hints::creator_from_url(&format!("https://www.thingiverse.com/{}", &s[..end])) {
                return Some(c);
            }
        }
    } else if site.ends_with("makerworld.com")
        || site.ends_with("thangs.com")
        || site.ends_with("cults3d.com")
        || site.ends_with("myminifactory.com")
    {
        for (i, _) in html.match_indices("href=\"") {
            let s = &html[i + 6..];
            let end = s.find('"').unwrap_or(s.len());
            let href = &s[..end];
            let full = if href.starts_with("http") {
                href.to_string()
            } else {
                format!("https://{site}{href}")
            };
            if let Some(c) = hints::creator_from_url(&full) {
                return Some(c);
            }
        }
    }
    None
}

fn script_blocks(html: &str, ty: &str) -> Vec<String> {
    let mut out = Vec::new();
    let needle = format!("type=\"{ty}\"");
    for (i, _) in html.match_indices(&needle) {
        let Some(open) = html[i..].find('>') else { continue };
        let start = i + open + 1;
        let Some(close) = html[start..].find("</script>") else { continue };
        out.push(html[start..start + close].trim().to_string());
    }
    out
}

/// `<meta property="og:title" content="...">` in either attribute order.
fn meta(html: &str, attr: &str, key: &str) -> Option<String> {
    let needle = format!("{attr}=\"{key}\"");
    for (i, _) in html.match_indices(&needle) {
        let start = html[..i].rfind("<meta")?;
        let end = html[i..].find('>')? + i;
        let tag = &html[start..end];
        if let Some(c) = attr_value(tag, "content") {
            if !c.trim().is_empty() {
                return Some(decode(c.trim()));
            }
        }
    }
    None
}

fn attr_value<'a>(tag: &'a str, attr: &str) -> Option<&'a str> {
    let needle = format!("{attr}=\"");
    let i = tag.find(&needle)? + needle.len();
    let end = tag[i..].find('"')? + i;
    Some(&tag[i..end])
}

fn tag_text(html: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let i = html.find(&open)?;
    let s = i + html[i..].find('>')? + 1;
    let e = s + html[s..].find(&format!("</{tag}>"))?;
    Some(decode(html[s..e].trim()))
}

fn cc_link(html: &str) -> Option<String> {
    let i = html.find("creativecommons.org/")?;
    let s = &html[i + 20..];
    let end = s.find(['"', '\'', '<', ' ', ')']).unwrap_or(s.len());
    let mut parts = s[..end].trim_end_matches('/').split('/');
    match parts.next()? {
        // creativecommons.org/publicdomain/zero/1.0/
        "publicdomain" => Some("CC0".into()),
        // creativecommons.org/licenses/by-nc-sa/4.0/ -> "CC BY-NC-SA"
        "licenses" => Some(format!("CC {}", parts.next()?.to_ascii_uppercase())),
        _ => None,
    }
}

fn license_phrase(html: &str) -> Option<String> {
    let text = html.to_ascii_lowercase();
    for key in [
        "creative commons - attribution",
        "creative commons attribution",
        "cc by",
        "cc0",
        "public domain",
        "standard digital file license",
    ] {
        if let Some(i) = text.find(key) {
            // `i` is a char boundary (the keys are ASCII and lowercasing ASCII keeps every
            // offset), `i + 80` need not be: cutting inside an umlaut or an en dash panics,
            // and the release profile aborts on a panic (#117).
            let mut end = (i + 80).min(html.len());
            while !html.is_char_boundary(end) {
                end -= 1;
            }
            let snippet = &html[i..end];
            let snippet = snippet.split('<').next().unwrap_or(snippet);
            if let Some(l) = hints::normalize_license(snippet) {
                return Some(l);
            }
        }
    }
    None
}

fn strip_site_suffix(title: &str, site: &str) -> String {
    let mut t = title.trim().to_string();
    for sep in [" | ", " – ", " - ", " · "] {
        if let Some(i) = t.rfind(sep) {
            let tail = t[i + sep.len()..].to_ascii_lowercase();
            if tail.contains("printables")
                || tail.contains("thingiverse")
                || tail.contains("makerworld")
                || tail.contains("thangs")
                || tail.contains("cults")
                || tail.contains("myminifactory")
                || tail.contains(site.split('.').next().unwrap_or(""))
            {
                t.truncate(i);
            }
        }
    }
    t.trim().to_string()
}

fn split_tags(s: &str) -> Vec<String> {
    s.split([',', ';'])
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect()
}

fn plausible(c: &str) -> bool {
    let f = hints::fold(c);
    f.len() >= 2 && f.chars().any(|x| x.is_alphabetic()) && c.len() <= 80
}

fn decode(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&#x27;", "'")
        .replace("&nbsp;", " ")
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>().trim_end())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRINTABLES: &str = include_str!("../tests/fixtures/pages/printables.html");
    const THINGIVERSE: &str = include_str!("../tests/fixtures/pages/thingiverse.html");

    /// #117: the 80 bytes after a license phrase may end inside a character. That slice
    /// panicked, and a release build aborts on a panic.
    #[test]
    fn license_phrase_cuts_at_a_character_boundary() {
        for tail in ["\u{e4}", "\u{2013}", "\u{1f600}"] {
            for pad in 70..80 {
                let html = format!("<p>cc by{}{tail}{tail} and more text</p>", "x".repeat(pad));
                let _ = license_phrase(&html);
            }
        }
        let umlauts = format!("Lizenz: CC BY-SA 4.0 {}", "\u{e4}".repeat(60));
        assert_eq!(license_phrase(&umlauts).as_deref(), Some("CC-BY-SA-4.0"));
    }

    #[test]
    fn printables_page() {
        let p = parse("https://www.printables.com/model/1234567-baby-rose-dragon", PRINTABLES);
        assert_eq!(p.title.as_deref(), Some("Baby Rose Dragon"));
        assert_eq!(p.creator.as_deref(), Some("Cinderwing3D"));
        assert_eq!(p.license.as_deref(), Some("CC-BY-NC-SA-4.0"));
        assert_eq!(p.tags, vec!["dragon", "articulated", "print in place"]);
        assert!(p.description.as_deref().unwrap().starts_with("An articulated"));
        assert_eq!(
            p.image.as_deref(),
            Some("https://media.printables.com/media/prints/1234567/images/1.jpg")
        );
        assert_eq!(p.site, "printables.com");
    }

    #[test]
    fn thingiverse_page() {
        let p = parse("https://www.thingiverse.com/thing:5212158", THINGIVERSE);
        assert_eq!(p.title.as_deref(), Some("Gridfinity Storage Bins"));
        assert_eq!(p.creator.as_deref(), Some("zackfreedman"));
        assert_eq!(p.license.as_deref(), Some("CC-BY-4.0"));
        assert_eq!(p.tags, vec!["gridfinity", "storage", "organizer"]);
        assert_eq!(p.description.as_deref(), Some("Modular bins for the Gridfinity system."));
    }

    const THANGS: &str = include_str!("../tests/fixtures/pages/thangs.html");
    const MAKERWORLD: &str = include_str!("../tests/fixtures/pages/makerworld.html");

    #[test]
    fn thangs_page_from_next_data() {
        let p = parse(
            "https://thangs.com/designer/Cinderwing3D/3d-model/Classic%20Crystal%20Dragon-1561367",
            THANGS,
        );
        assert_eq!(p.title.as_deref(), Some("Classic Crystal Dragon"));
        assert_eq!(p.creator.as_deref(), Some("Cinderwing3D"));
        assert_eq!(p.license, None, "the designer's own terms file is not a license id");
        assert_eq!(
            p.tags[..3],
            ["articulated".to_string(), "print-in-place".to_string(), "flexi".to_string()]
        );
        assert!(p.description.as_deref().unwrap().starts_with("Hi, I'm Tracy!"));
        assert_eq!(p.site, "thangs.com");
    }

    #[test]
    fn makerworld_page_from_next_data() {
        let p = parse("https://makerworld.com/en/models/1052-gridfinity-bins", MAKERWORLD);
        assert_eq!(p.title.as_deref(), Some("Gridfinity Bins"));
        assert_eq!(p.creator.as_deref(), Some("Zack Freedman"));
        assert_eq!(p.license.as_deref(), Some("CC-BY-NC-SA-4.0"), "bare MakerWorld code");
        assert_eq!(p.tags, vec!["gridfinity", "storage"]);
        assert_eq!(p.description.as_deref(), Some("Bins for the Gridfinity system."));
        // a page without the Next.js data still yields title and creator from OpenGraph
        let og = r#"<html><head><meta property="og:title" content="Cute Thing by Someone | MakerWorld: Download Free 3D Models"><meta property="og:description" content="x"></head></html>"#;
        let p = parse("https://makerworld.com/en/models/2", og);
        assert_eq!(p.title.as_deref(), Some("Cute Thing"));
        assert_eq!(p.creator.as_deref(), Some("Someone"));
    }

    #[test]
    fn generic_page_and_guards() {
        let html = r#"<html><head><title>Cute Thing | MakerWorld</title><meta property="og:description" content="Some &amp; thing"><a href="/en/@Someone">x</a><link rel="license" href="https://creativecommons.org/publicdomain/zero/1.0/"></head></html>"#;
        let p = parse("https://makerworld.com/en/models/1", html);
        assert_eq!(p.title.as_deref(), Some("Cute Thing"));
        assert_eq!(p.description.as_deref(), Some("Some & thing"));
        assert_eq!(p.creator.as_deref(), Some("Someone"));
        assert_eq!(p.license.as_deref(), Some("CC0-1.0"));
        assert!(host_allowed("https://www.printables.com/model/1"));
        assert!(host_allowed("https://thangs.com/designer/x"));
        assert!(!host_allowed("https://example.com/model/1"));
        assert!(!host_allowed("https://printables.com.evil.net/"));
        assert!(matches!(fetch_html("https://example.com/x"), Err(EngineError::PageFetch(_))));
        assert!(matches!(fetch_html("file:///etc/passwd"), Err(EngineError::PageFetch(_))));
    }

    #[test]
    fn cover_pictures_come_from_named_https_hosts_and_are_told_by_their_bytes() {
        assert!(image_allowed("https://media.printables.com/media/prints/1/images/1.jpg"));
        assert!(image_allowed("https://cdn.thingiverse.com/assets/1.jpg?x=1"));
        for bad in [
            "http://media.printables.com/1.jpg",
            "https://127.0.0.1/1.jpg",
            "https://0x7f.0.0.1/1.jpg",
            "https://0x7f.1/1.jpg",
            "https://2130706433/1.jpg",
            "https://localhost./1.jpg",
            "https://nas.local./1.jpg",
            "https://printer.lan/1.jpg",
            "https://intranet/1.jpg",
            "https://media.printables.com%2f@127.0.0.1/1.jpg",
            "https://192.168.1.10:8443/1.jpg",
            "https://[::1]/1.jpg",
            "https://localhost/1.jpg",
            "https://nas.local/1.jpg",
            "https://user@media.printables.com/1.jpg",
            "file:///etc/passwd",
            "data:image/png;base64,AAAA",
        ] {
            assert!(!image_allowed(bad), "{bad}");
        }
        assert!(
            image_allowed("https://MEDIA.Printables.com./1.jpg"),
            "a trailing dot and capitals are the same host"
        );
        for (ip, public) in [
            ("93.184.216.34", true),
            ("2606:4700::6810:84e5", true),
            ("127.0.0.1", false),
            ("10.1.2.3", false),
            ("192.168.1.10", false),
            ("172.16.0.1", false),
            ("169.254.169.254", false),
            ("100.64.0.1", false),
            ("0.0.0.0", false),
            ("::1", false),
            ("::ffff:192.168.1.10", false),
            ("fd00::1", false),
            ("fe80::1", false),
        ] {
            assert_eq!(is_public_ip(ip.parse().unwrap()), public, "{ip}");
        }
        assert_eq!(image_kind(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0]), Some("jpg"));
        assert_eq!(image_kind(b"\x89PNG\r\n\x1a\n...."), Some("png"));
        assert_eq!(image_kind(b"RIFF\x10\0\0\0WEBPVP8 "), Some("webp"));
        assert_eq!(image_kind(b"<!doctype html><html>"), None);
        assert_eq!(image_kind(b"<svg xmlns='http://www.w3.org/2000/svg'/>"), None);
        assert_eq!(image_kind(b""), None);
    }

    #[test]
    fn an_expired_picture_link_is_replaced_by_reading_the_page_again() {
        use std::cell::RefCell;
        let page = |img: &str| format!(r#"<meta property="og:image" content="{img}">"#);
        let jpg = vec![0xFF, 0xD8, 0xFF, 0xE0, 7];
        let pages = RefCell::new(0);
        let fetch_page = |_: &str| {
            *pages.borrow_mut() += 1;
            Ok(page("https://cdn.example.com/new.jpg"))
        };
        let fetch_picture = |u: &str| {
            if u.ends_with("new.jpg") {
                Ok(jpg.clone())
            } else {
                Err(EngineError::PageFetch(format!("{u}: HTTP 403")))
            }
        };
        // a link that still works needs no second page read
        let c = cover_bytes(
            "https://www.printables.com/model/1",
            Some("https://cdn.example.com/new.jpg"),
            fetch_page,
            fetch_picture,
        )
        .unwrap();
        assert!(c.page.is_none());
        assert_eq!(*pages.borrow(), 0);
        // an expired one does, and the fresh page comes back for the cache
        let c = cover_bytes(
            "https://www.printables.com/model/1",
            Some("https://cdn.example.com/old.jpg"),
            fetch_page,
            fetch_picture,
        )
        .unwrap();
        assert_eq!(c.bytes, jpg);
        assert_eq!(c.page.unwrap().image.as_deref(), Some("https://cdn.example.com/new.jpg"));
        assert_eq!(*pages.borrow(), 1);
        // a page whose picture is not a picture, or that names a local address, yields an error
        assert!(cover_bytes("https://www.printables.com/model/1", None, fetch_page, |_: &str| Ok(
            b"<html>".to_vec()
        ))
        .is_err());
        assert!(cover_bytes(
            "https://www.printables.com/model/1",
            None,
            |_: &str| Ok(page("https://192.168.1.1/x.jpg")),
            fetch_picture
        )
        .is_err());
    }
}
