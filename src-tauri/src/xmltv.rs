//! External XMLTV EPG support.
//!
//! Downloads one or more XMLTV guide files (plain or gzipped), parses the
//! `<programme>` entries and stores them in the `xmltv_programmes` cache table,
//! keyed by the XMLTV `channel` id. Channels are matched to this data by their
//! `epg_channel_id` (tvg-id) when their provider offers no EPG of its own.

use std::io::Read;

use anyhow::{Context, Result};
use chrono::{FixedOffset, TimeZone, Utc};
use flate2::read::GzDecoder;
use quick_xml::Reader;
use quick_xml::events::Event;

use std::collections::{HashMap, HashSet};

use crate::{
    log::{info, log, warn},
    settings, source_type, sql,
    types::{CountryCount, XmltvChannelHit, XmltvSourceStatus},
    utils, xtream,
};

/// Guard against a malformed/huge feed exhausting memory.
const MAX_PROGRAMMES: usize = 2_000_000;
/// Largest guide download accepted, compressed or not.
const MAX_DOWNLOAD_BYTES: usize = 512 * 1024 * 1024;
/// Largest decompressed guide accepted (a gzip bomb stops here).
const MAX_XML_BYTES: u64 = 1024 * 1024 * 1024;
/// Drop programmes that ended more than this long ago.
const STALE_SECS: i64 = 24 * 60 * 60;

/// Fetches every configured XMLTV source and rebuilds the programme cache.
/// Best-effort: a failing source is logged and skipped; other sources still load.
///
/// Xtream providers offer a guide of their own under `xmltv.php`; it is
/// loaded for every enabled one, after the configured guides.
pub async fn refresh() -> Result<()> {
    let urls = settings::get_xmltv_sources()?;
    let guides = guides(&urls)?;
    if guides.is_empty() {
        sql::replace_xmltv_programmes(&[])?;
        settings::set_xmltv_status(&HashMap::new())?;
        return Ok(());
    }
    let mut status = settings::get_xmltv_status().unwrap_or_default();
    status.retain(|key, _| guides.iter().any(|g| g.key == *key));
    let now = Utc::now().timestamp();
    let cutoff = now - STALE_SECS;
    let client = utils::list_client_builder().build()?;
    let mut programmes: Vec<(String, i64, i64, String, Option<String>)> = Vec::new();
    // Normalized-name -> channel id, for the name-based matching fallback used
    // when a channel's tvg-id does not equal the XMLTV channel id (common with
    // Xtream providers whose epg_channel_id values are opaque hashes).
    let mut channels: Vec<(String, String)> = Vec::new();

    let mut failures = 0usize;
    let mut loaded = 0usize;
    for (index, guide) in guides.iter().enumerate() {
        let entry = status.entry(guide.key.clone()).or_default();
        entry.url = guide.key.clone();
        match fetch_and_parse(&client, guide, cutoff).await {
            Ok((mut new_programmes, new_channels)) => {
                loaded += 1;
                if guide.is_provider() {
                    // A guide the user chose wins: two for one channel would
                    // show overlapping programmes.
                    let known: HashSet<&str> = programmes.iter().map(|p| p.0.as_str()).collect();
                    new_programmes.retain(|p| !known.contains(p.0.as_str()));
                }
                info(format!("XMLTV: loaded {} programmes", new_programmes.len()));
                let channel_ids: HashSet<&str> =
                    new_programmes.iter().map(|p| p.0.as_str()).collect();
                entry.updated = Some(now);
                entry.programmes = Some(new_programmes.len());
                entry.channels = Some(channel_ids.len());
                entry.error = None;
                programmes.extend(new_programmes);
                channels.extend(new_channels);
            }
            Err(e) => {
                // A provider that never had a guide has nothing to keep.
                if !guide.is_provider() || entry.updated.is_some() {
                    failures += 1;
                }
                entry.error = Some(crate::redact::redact(&format!("{e:#}")));
                log(format!("{:?}", e.context("XMLTV source failed")));
            }
        }
        if programmes.len() >= MAX_PROGRAMMES {
            warn(format!(
                "XMLTV: reached the {MAX_PROGRAMMES} programme cap, skipping remaining sources"
            ));
            // Skipped sources count as failed, so the merge below keeps what
            // they provided last time instead of dropping it.
            for skipped in &guides[index + 1..] {
                failures += 1;
                let entry = status.entry(skipped.key.clone()).or_default();
                entry.url = skipped.key.clone();
                entry.error = Some(format!(
                    "skipped: the guides reached the limit of {MAX_PROGRAMMES} programmes"
                ));
            }
            break;
        }
    }

    if let Err(e) = settings::set_xmltv_status(&status) {
        log(format!(
            "{:?}",
            e.context("failed to store the XMLTV status")
        ));
    }
    if loaded == 0 {
        if urls.is_empty() {
            // Only provider guides, which not every provider has: nothing to
            // report, and nothing to try again before the next interval.
            settings::set_xmltv_last_updated(now)?;
            return Ok(());
        }
        // Nothing loaded (offline, provider down): keep the guide we have.
        anyhow::bail!("All XMLTV sources failed, keeping the cached guide");
    }
    let partial = failures > 0;
    // Two guides often carry the same channel id (IPTV-EPG and EPGShare for
    // one country): keep one programme per channel and start time.
    let mut seen: HashSet<(String, i64)> = HashSet::with_capacity(programmes.len());
    programmes.retain(|p| seen.insert((p.0.clone(), p.1)));
    drop(seen);
    let (programme_count, channel_count) = (programmes.len(), channels.len());
    tokio::task::spawn_blocking(move || -> Result<()> {
        if partial {
            // Keep what the failed sources provided last time; only the
            // channels that were just loaded are replaced.
            sql::merge_xmltv_programmes(&programmes, cutoff)?;
            sql::merge_xmltv_channels(&channels)?;
        } else {
            sql::replace_xmltv_programmes(&programmes)?;
            sql::replace_xmltv_channels(&channels)?;
        }
        sql::checkpoint_wal();
        Ok(())
    })
    .await??;
    settings::set_xmltv_last_updated(now)?;
    info(format!(
        "XMLTV: stored {} programmes and {} channel name mappings",
        programme_count, channel_count
    ));
    Ok(())
}

/// Refreshes the XMLTV cache when sources are configured and the last refresh
/// is older than `max_age_secs` (or never happened). Returns whether it ran.
///
/// A source that was added since (no status yet) makes it due at once, and
/// once every source was removed the cached guide is cleared.
pub async fn refresh_if_due(max_age_secs: i64) -> Result<bool> {
    let guides = guides(&settings::get_xmltv_sources()?)?;
    if guides.is_empty() {
        if !sql::has_xmltv_programmes()? {
            return Ok(false);
        }
        refresh().await?;
        return Ok(true);
    }
    let now = Utc::now().timestamp();
    let status = settings::get_xmltv_status().unwrap_or_default();
    let new_source = guides.iter().any(|g| !status.contains_key(&g.key));
    if !new_source && settings::get_xmltv_last_updated()?.is_some_and(|t| now - t < max_age_secs) {
        return Ok(false);
    }
    refresh().await?;
    Ok(true)
}

type Programme = (String, i64, i64, String, Option<String>);

/// A guide to load.
struct Guide {
    /// What its status is stored under: the address of a configured guide,
    /// or `xtream:<source id>`. A provider's address holds the login, so it
    /// is only put together for the download.
    key: String,
    url: String,
    user_agent: Option<String>,
}

const PROVIDER_KEY: &str = "xtream:";

impl Guide {
    fn is_provider(&self) -> bool {
        self.key.starts_with(PROVIDER_KEY)
    }
}

fn guides(urls: &[String]) -> Result<Vec<Guide>> {
    let mut guides: Vec<Guide> = urls
        .iter()
        .map(|url| Guide {
            key: url.clone(),
            url: url.clone(),
            user_agent: None,
        })
        .collect();
    for source in sql::get_enabled_sources()? {
        if source.source_type != source_type::XTREAM {
            continue;
        }
        let Some(id) = source.id else { continue };
        match xtream::guide_url(&source) {
            Ok(url) => guides.push(Guide {
                key: format!("{PROVIDER_KEY}{id}"),
                url,
                user_agent: utils::get_user_agent_from_source(&source).ok(),
            }),
            Err(e) => log(format!("{:?}", e.context("provider guide address"))),
        }
    }
    Ok(guides)
}

async fn fetch_and_parse(
    client: &reqwest::Client,
    guide: &Guide,
    cutoff: i64,
) -> Result<(Vec<Programme>, Vec<(String, String)>)> {
    let url = guide.url.as_str();
    let mut request = client.get(url);
    if let Some(user_agent) = &guide.user_agent {
        request = request.header(reqwest::header::USER_AGENT, user_agent);
    }
    let mut resp = request.send().await?.error_for_status()?;
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if bytes.len() + chunk.len() > MAX_DOWNLOAD_BYTES {
            anyhow::bail!(
                "XMLTV guide is larger than {} MB",
                MAX_DOWNLOAD_BYTES / 1024 / 1024
            );
        }
        bytes.extend_from_slice(&chunk);
    }
    // gzip if the magic bytes match or the URL clearly points at a .gz file.
    let is_gzip = bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b
        || url.trim_end_matches(['?', '#']).ends_with(".gz");
    // Decompressing and parsing a guide takes seconds: blocking thread.
    tokio::task::spawn_blocking(move || {
        let xml = if is_gzip {
            let mut decoded = Vec::new();
            GzDecoder::new(&bytes[..])
                .take(MAX_XML_BYTES + 1)
                .read_to_end(&mut decoded)
                .context("Failed to gunzip XMLTV")?;
            if decoded.len() as u64 > MAX_XML_BYTES {
                anyhow::bail!("Decompressed XMLTV guide is too large");
            }
            String::from_utf8_lossy(&decoded).into_owned()
        } else {
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let mut programmes = Vec::new();
        let mut channels = Vec::new();
        parse_xmltv(&xml, cutoff, &mut programmes, &mut channels)?;
        // An error page is well-formed often enough.
        if programmes.is_empty() && channels.is_empty() {
            anyhow::bail!("The guide holds no channels");
        }
        Ok((programmes, channels))
    })
    .await?
}

/// Programmes without an end that no other one follows are given this long.
const DEFAULT_LENGTH_SECS: i64 = 60 * 60;
/// Longest gap to the next programme taken for the length of one without end.
const MAX_LENGTH_SECS: i64 = 6 * 60 * 60;

/// Appends the text of a node to `text`. References (`&amp;`) and CDATA
/// sections arrive as events of their own, so a title comes in pieces.
fn append_reference(text: &mut String, reference: &quick_xml::events::BytesRef) {
    if let Ok(Some(c)) = reference.resolve_char_ref() {
        text.push(c);
        return;
    }
    let name = reference.decode().unwrap_or_default();
    match quick_xml::escape::resolve_predefined_entity(&name) {
        Some(resolved) => text.push_str(resolved),
        // Not declared in XML ("&nbsp;"): shown as it is.
        None => {
            text.push('&');
            text.push_str(&name);
            text.push(';');
        }
    }
}

/// An attribute's value; as written when it holds an unknown reference.
fn attribute_value(attr: &quick_xml::events::attributes::Attribute) -> String {
    match attr.normalized_value(quick_xml::XmlVersion::Implicit1_0) {
        Ok(value) => value.into_owned(),
        Err(_) => String::from_utf8_lossy(attr.value.as_ref()).into_owned(),
    }
}

/// The element whose text is being read.
#[derive(Clone, Copy, PartialEq)]
enum Reading {
    Nothing,
    DisplayName,
    Title,
    Description,
}

/// Parses XMLTV content, appending programmes that end after `cutoff` to `out`.
/// Returns how many programmes were appended.
fn parse_xmltv(
    xml: &str,
    cutoff: i64,
    out: &mut Vec<Programme>,
    channels: &mut Vec<(String, String)>,
) -> Result<usize> {
    let mut reader = Reader::from_str(xml);
    // Guides are often written by hand: a bare "&" in a title must not cost
    // the whole guide.
    reader.config_mut().allow_dangling_amp = true;
    let first = out.len();

    // Current <programme> being read.
    let mut cur_channel: Option<String> = None;
    let mut cur_start: Option<i64> = None;
    let mut cur_stop: Option<i64> = None;
    let mut cur_title: Option<String> = None;
    let mut cur_desc: Option<String> = None;
    // Current <channel> being read (for the name index).
    let mut chan_id: Option<String> = None;
    let mut chan_norms: Vec<String> = Vec::new();
    // Text of the current element, collected until it ends.
    let mut reading = Reading::Nothing;
    let mut text = String::new();
    // Programmes that came without an end.
    let mut open_ended: Vec<usize> = Vec::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.name().as_ref() {
                b"channel" => {
                    chan_id = None;
                    chan_norms.clear();
                    for attr in e.attributes().flatten() {
                        if attr.key.as_ref() == b"id" {
                            let id = attribute_value(&attr);
                            // Index the id itself (minus any country suffix), too.
                            let norm = normalize_name(&id);
                            if !norm.is_empty() {
                                chan_norms.push(norm);
                            }
                            chan_id = Some(id);
                        }
                    }
                }
                b"programme" => {
                    cur_channel = None;
                    cur_start = None;
                    cur_stop = None;
                    cur_title = None;
                    cur_desc = None;
                    for attr in e.attributes().flatten() {
                        match attr.key.as_ref() {
                            b"channel" => cur_channel = Some(attribute_value(&attr)),
                            b"start" => cur_start = parse_xmltv_time(&attribute_value(&attr)),
                            b"stop" => cur_stop = parse_xmltv_time(&attribute_value(&attr)),
                            _ => {}
                        }
                    }
                }
                b"display-name" => {
                    reading = Reading::DisplayName;
                    text.clear();
                }
                b"title" => {
                    reading = Reading::Title;
                    text.clear();
                }
                b"desc" => {
                    reading = Reading::Description;
                    text.clear();
                }
                _ => {}
            },
            Ok(Event::Text(e)) if reading != Reading::Nothing => {
                text.push_str(&e.decode().unwrap_or_default());
            }
            Ok(Event::CData(e)) if reading != Reading::Nothing => {
                text.push_str(&e.decode().unwrap_or_default());
            }
            Ok(Event::GeneralRef(e)) if reading != Reading::Nothing => {
                append_reference(&mut text, &e);
            }
            Ok(Event::End(e)) => match e.name().as_ref() {
                b"display-name" | b"title" | b"desc" => {
                    let value = text.trim();
                    match reading {
                        Reading::DisplayName => {
                            let norm = normalize_name(value);
                            if !norm.is_empty() {
                                chan_norms.push(norm);
                            }
                        }
                        Reading::Title if cur_title.is_none() => {
                            cur_title = Some(value.to_string());
                        }
                        Reading::Description if cur_desc.is_none() => {
                            cur_desc = Some(value.to_string());
                        }
                        _ => {}
                    }
                    reading = Reading::Nothing;
                    text.clear();
                }
                b"channel" => {
                    if let Some(id) = chan_id.take() {
                        chan_norms.sort();
                        chan_norms.dedup();
                        for norm in chan_norms.drain(..) {
                            channels.push((norm, id.clone()));
                        }
                    }
                }
                b"programme" => {
                    if let (Some(channel), Some(start)) = (cur_channel.take(), cur_start)
                        && !channel.is_empty()
                        && cur_stop.unwrap_or(start + MAX_LENGTH_SECS) > cutoff
                    {
                        if cur_stop.is_none() {
                            open_ended.push(out.len());
                        }
                        out.push((
                            channel,
                            start,
                            cur_stop.unwrap_or(start + DEFAULT_LENGTH_SECS),
                            cur_title.take().unwrap_or_default(),
                            cur_desc.take().filter(|d| !d.is_empty()),
                        ));
                        if out.len() >= MAX_PROGRAMMES {
                            break;
                        }
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(e) => return Err(anyhow::anyhow!("XMLTV parse error: {e}")),
            _ => {}
        }
    }
    set_missing_ends(out, first, &open_ended);
    Ok(out.len() - first)
}

/// A programme without an end lasts until the next one on its channel.
fn set_missing_ends(programmes: &mut [Programme], first: usize, open_ended: &[usize]) {
    if open_ended.is_empty() {
        return;
    }
    let mut starts: HashMap<String, Vec<i64>> = HashMap::new();
    for (channel, start, ..) in &programmes[first..] {
        starts.entry(channel.clone()).or_default().push(*start);
    }
    for list in starts.values_mut() {
        list.sort_unstable();
    }
    for &index in open_ended {
        let (channel, start, end, ..) = &mut programmes[index];
        let next = starts
            .get(channel)
            .and_then(|list| list.get(list.partition_point(|s| s <= start)).copied());
        if let Some(next) = next.filter(|next| next - *start <= MAX_LENGTH_SECS) {
            *end = next;
        }
    }
}

/// Quality / country / feed-noise tokens dropped when normalizing a channel
/// name so that, e.g., "SY: beIN Sports 1 SD 576p1", "SD: beIN Sports 1",
/// "TR - beIN SPORTS 1" and the XMLTV id "beINSPORTS1.tr" all collapse to the
/// same key "beinsports1". Includes ISO-3166 alpha-2 country codes (common as
/// leading prefixes in IPTV playlists) and quality/backup markers.
const NAME_STOPWORDS: &[&str] = &[
    // quality / format
    "sd",
    "hd",
    "fhd",
    "uhd",
    "shd",
    "hq",
    "lq",
    "4k",
    "8k",
    "2k",
    "vip",
    "raw",
    "backup",
    "bk",
    "h264",
    "h265",
    "hevc",
    "avc",
    "fullhd",
    "ultrahd",
    "hdtv",
    "fps",
    "50fps",
    "60fps",
    "multi",
    "full",
    "mobile",
    "tvchannel",
    "channel",
    "tv",
    // ISO 3166-1 alpha-2 country codes
    "af",
    "al",
    "dz",
    "ad",
    "ao",
    "ar",
    "am",
    "au",
    "at",
    "az",
    "bh",
    "bd",
    "by",
    "be",
    "bj",
    "bo",
    "ba",
    "br",
    "bg",
    "kh",
    "cm",
    "ca",
    "cl",
    "cn",
    "co",
    "cr",
    "hr",
    "cu",
    "cy",
    "cz",
    "dk",
    "do",
    "ec",
    "eg",
    "sv",
    "ee",
    "et",
    "fi",
    "fr",
    "ge",
    "de",
    "gh",
    "gr",
    "gt",
    "hn",
    "hk",
    "hu",
    "is",
    "in",
    "id",
    "ir",
    "iq",
    "ie",
    "il",
    "it",
    "jp",
    "jo",
    "kz",
    "ke",
    "kw",
    "kg",
    "lv",
    "lb",
    "ly",
    "lt",
    "lu",
    "mk",
    "my",
    "mt",
    "mx",
    "md",
    "mc",
    "me",
    "ma",
    "nl",
    "nz",
    "ng",
    "no",
    "om",
    "pk",
    "ps",
    "pa",
    "py",
    "pe",
    "ph",
    "pl",
    "pt",
    "qa",
    "ro",
    "ru",
    "sa",
    "rs",
    "sg",
    "sk",
    "si",
    "so",
    "za",
    "kr",
    "es",
    "lk",
    "sd",
    "se",
    "ch",
    "sy",
    "tw",
    "tj",
    "th",
    "tn",
    "tr",
    "tm",
    "ua",
    "ae",
    "uk",
    "gb",
    "us",
    "uy",
    "uz",
    "ve",
    "vn",
    "ye",
];

static RESOLUTION_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"^\d{2,4}p\d*$").unwrap());

/// Folds the accented letters of European channel names to ASCII, so
/// "Habertürk", "Sözcü" and "Zürich" match guides that spell them plainly.
fn fold_char(c: char) -> Option<&'static str> {
    Some(match c {
        'ä' | 'à' | 'á' | 'â' | 'ã' | 'å' | 'ą' => "a",
        'ç' | 'č' | 'ć' => "c",
        'é' | 'è' | 'ê' | 'ë' | 'ę' | 'ě' => "e",
        'ğ' => "g",
        'ı' | 'í' | 'ì' | 'î' | 'ï' => "i",
        'ł' => "l",
        'ñ' | 'ń' => "n",
        'ö' | 'ò' | 'ó' | 'ô' | 'õ' | 'ø' => "o",
        'ř' => "r",
        'ş' | 'š' | 'ś' => "s",
        'ß' => "ss",
        'ü' | 'ù' | 'ú' | 'û' | 'ů' => "u",
        'ý' => "y",
        'ž' | 'ź' | 'ż' => "z",
        // What is left of the dot of "İ" once lowercased ("i" + U+0307).
        '\u{307}' => "",
        _ => return None,
    })
}

/// Normalizes a channel name/id to a comparison key: lowercased, accents
/// folded, split on any non-alphanumeric char, quality/country/resolution
/// tokens dropped, remaining tokens concatenated. "tv" is a stopword, but
/// "TV 5" keeps it ("tv5") so it does not collapse to a bare number. Used for
/// the name-based EPG matching fallback.
pub fn normalize_name(s: &str) -> String {
    let mut folded = String::with_capacity(s.len());
    for c in s.to_lowercase().chars() {
        match fold_char(c) {
            Some(ascii) => folded.push_str(ascii),
            None => folded.push(c),
        }
    }
    let tokens: Vec<&str> = folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    let mut result = String::new();
    for (i, token) in tokens.iter().enumerate() {
        let keep_tv = *token == "tv"
            && tokens
                .get(i + 1)
                .is_some_and(|next| next.chars().all(|c| c.is_ascii_digit()));
        // "BR Fernsehen" and "HR Fernsehen" are not Brazil and Croatia.
        let keep_code = matches!(*token, "br" | "hr")
            && tokens
                .get(i + 1)
                .is_some_and(|next| next.starts_with("fernsehen"));
        if !keep_tv
            && !keep_code
            && (NAME_STOPWORDS.contains(token) || RESOLUTION_RE.is_match(token))
        {
            continue;
        }
        result.push_str(token);
    }
    if result.is_empty() {
        // "DE: BR HD" is a channel called BR.
        let codes = tokens
            .iter()
            .filter(|t| matches!(**t, "br" | "hr"))
            .copied();
        result.extend(codes.take(1));
    }
    result
}

/// Channels that guides list under another name than playlists do, as
/// [`normalize_name`] spells both. Each group is one channel.
const SAME_CHANNEL: &[&[&str]] = &[
    &[
        "ard",
        "daserste",
        "erste",
        "arddaserste",
        "daserstedeutschesfernsehen",
    ],
    &["zdf", "zweitesdeutschesfernsehen"],
    &[
        "br",
        "brfernsehen",
        "brfernsehensud",
        "brsued",
        "bayerischesfernsehen",
    ],
    &["hr", "hrfernsehen", "hessenfernsehen"],
    &["wdr", "wdrfernsehen", "wdrkoln"],
    &[
        "ndr",
        "ndrfernsehen",
        "ndrfernsehenniedersachsen",
        "ndrniedersachsen",
    ],
    &["mdr", "mdrfernsehen", "mdrsachsen"],
    &["swr", "swrfernsehen", "swrbw", "swrfernsehenbw", "swrsr"],
    &["swrrp", "swrfernsehenrp"],
    &["rbb", "rbbfernsehen", "rbbberlin", "rbbfernsehenberlin"],
    &["sat1", "sat1deutschland"],
    &["pro7", "prosieben"],
    &["pro7maxx", "prosiebenmaxx"],
    &["kabel1", "kabeleins"],
    &["kabel1doku", "kabeleinsdoku"],
    &["rtl2", "rtlzwei"],
    &["superrtl", "rtlsuper", "toggo"],
    &["voxup", "voxupde"],
    &["nitro", "rtlnitro"],
    &["n24", "welt"],
    &["n24doku", "weltdoku", "weltn24doku"],
    &[
        "servus",
        "servustv",
        "servustvdeutschland",
        "servusdeutschland",
    ],
    &["sky13thstreet", "13thstreet", "13street"],
    &["syfy", "skysyfy"],
    &["sportdigital", "sportdigitalfussball"],
    &["skycinemapremieren", "skycinemapremiere"],
    &["spiegelwissen", "spiegeltvwissen"],
    &[
        "curiositypoweredspiegel",
        "curiositypoweredbyspiegel",
        "curiositychannel",
        "curiosity",
    ],
    &["magentatvinfo", "magentainfo"],
    &["kanal7eu", "kanal7avrupa", "kanal7int"],
    &["tgrteu", "tgrtavrupa"],
    &["eurod", "kanaldavrupa", "kanaldeu"],
    &["eurostar", "startvavrupa", "stareu"],
    &["trtsporyildiz", "trtspor2", "trtspor2yildiz"],
    &["trtdiyanetcocuk", "diyanetcocuk"],
    &["sinematv1001", "sinema1001"],
    &["sinematv1002", "sinema1002"],
    &["sinematv", "sinema"],
    &["fox", "now", "nowtv", "foxturkiye"],
    &["cnbcinternational", "cnbc", "cnbceurope"],
];

/// The keys to look a channel up by, best first: its normalized name, other
/// names of the same channel, then spellings that differ only in a word
/// guides leave out.
pub fn name_keys(name: &str) -> Vec<String> {
    let base = normalize_name(name);
    if base.is_empty() {
        return Vec::new();
    }
    let mut keys = vec![base.clone()];
    let mut add = |key: String| {
        if key.chars().count() > 1 && !keys.contains(&key) {
            keys.push(key);
        }
    };
    for group in SAME_CHANNEL.iter().filter(|g| g.contains(&base.as_str())) {
        group.iter().for_each(|key| add(key.to_string()));
    }
    // A prefix that is no country is no part of the name either.
    if let Some(prefix) = COUNTRY_PREFIX_RE.find(name) {
        let rest = normalize_name(&name[prefix.end()..]);
        if rest != base {
            add(rest.clone());
            if let Some(stem) = rest.strip_suffix('1') {
                add(stem.to_string());
            }
        }
    }
    let shorter = base.replace("fernsehen", "");
    if shorter != base {
        add(shorter);
    }
    if let Some(number) = base.strip_prefix("bundesliga")
        && !number.is_empty()
        && number.chars().all(|c| c.is_ascii_digit())
    {
        add(format!("skysportbundesliga{number}"));
    }
    // The first of several channels often goes without its number. Only for
    // names of some length: "3" and "TV 1" say nothing without it.
    match base.strip_suffix('1') {
        Some(stem) if stem.chars().count() >= 5 && stem.chars().all(|c| !c.is_ascii_digit()) => {
            add(stem.to_string());
        }
        None if base.chars().count() >= 5 && base.chars().all(|c| !c.is_ascii_digit()) => {
            add(format!("{base}1"));
        }
        _ => {}
    }
    keys
}

/// Finds the XMLTV channel for a playlist channel by its name. `candidates`
/// returns the guide channels under a key, with their upcoming programmes.
pub fn find_by_name(
    name: &str,
    mut candidates: impl FnMut(&str) -> Result<Vec<(String, i64)>>,
) -> Result<Option<String>> {
    let country = country_of_name(name);
    for (index, key) in name_keys(name).iter().enumerate() {
        let mut found = candidates(key)?;
        if index > 0 && country.is_some() {
            // Another name is a guess, too weak to cross a border on.
            found.retain(|(id, _)| {
                let id_country = country_of_id(id);
                id_country.is_none() || id_country == country
            });
        }
        if let Some(id) = pick_channel(name, found) {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// Letter pairs of a key, sorted, to compare two names by.
fn pairs(key: &str) -> Vec<(char, char)> {
    let chars: Vec<char> = key.chars().collect();
    let mut pairs: Vec<(char, char)> = chars.windows(2).map(|w| (w[0], w[1])).collect();
    pairs.sort_unstable();
    pairs
}

/// How alike two names are, from 0 to 1 (the share of common letter pairs).
fn similarity(a: &[(char, char)], b: &[(char, char)]) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let (mut i, mut j, mut common) = (0, 0, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                common += 1;
                i += 1;
                j += 1;
            }
        }
    }
    2.0 * common as f64 / (a.len() + b.len()) as f64
}

/// Below this a guide channel is no suggestion.
const MIN_SIMILARITY: f64 = 0.55;

/// Finds guide channels with a name like a playlist channel's.
pub struct Suggester {
    entries: Vec<SuggesterEntry>,
}

struct SuggesterEntry {
    id: String,
    country: Option<String>,
    digits: String,
    pairs: Vec<(char, char)>,
}

fn digits(key: &str) -> String {
    key.chars().filter(char::is_ascii_digit).collect()
}

impl Suggester {
    /// `names`: (normalized name, id) of the guide channels to suggest.
    pub fn new(names: impl Iterator<Item = (String, String)>) -> Self {
        Self {
            entries: names
                .map(|(norm, id)| SuggesterEntry {
                    country: country_of_id(&id),
                    digits: digits(&norm),
                    pairs: pairs(&norm),
                    id,
                })
                .collect(),
        }
    }

    /// The ids most like `name`, best first.
    pub fn suggest(&self, name: &str, limit: usize) -> Vec<String> {
        let country = country_of_name(name);
        let key = normalize_name(name);
        let (key_pairs, key_digits) = (pairs(&key), digits(&key));
        let mut best: HashMap<&str, f64> = HashMap::new();
        for entry in &self.entries {
            let mut score = similarity(&key_pairs, &entry.pairs);
            if entry.digits != key_digits {
                // "Sport 3" is not "Sport 4", however alike they look.
                score -= 0.3;
            }
            if country.is_some() && entry.country.is_some() {
                score += if entry.country == country { 0.1 } else { -0.2 };
            }
            if score >= MIN_SIMILARITY {
                let known = best.entry(entry.id.as_str()).or_insert(score);
                *known = known.max(score);
            }
        }
        let mut best: Vec<(&str, f64)> = best.into_iter().collect();
        best.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        best.into_iter()
            .take(limit)
            .map(|(id, _)| id.to_string())
            .collect()
    }
}

/// "[UK] x" needs no separator; "TR: x", "DE| x" and "TR - x" do, so a
/// two-letter word such as "TV Asia" is no prefix. A hyphen needs a space
/// next to it: "Al-Jazeera" and "TV-1000" are names, not countries.
static COUNTRY_PREFIX_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"^\s*(?:\[([A-Za-z]{2})\]|([A-Za-z]{2})(?:\s*[:|]|\s+-|-\s))").unwrap()
});

/// The country code a playlist name is prefixed with ("TR: Kanal D",
/// "DE| ARD", "[UK] - BBC One"), lowercased as written. "SD:" and "HD:" are
/// quality markers, not Sudan.
pub fn country_prefix(name: &str) -> Option<String> {
    let captures = COUNTRY_PREFIX_RE.captures(name)?;
    let code = captures
        .get(1)
        .or_else(|| captures.get(2))?
        .as_str()
        .to_ascii_lowercase();
    if matches!(code.as_str(), "sd" | "hd" | "tv") {
        return None;
    }
    Some(code)
}

/// [`country_prefix`] with "uk" folded into "gb", to compare with ids. None
/// for what is no country ("ZT: beIN Sports 1").
fn country_of_name(name: &str) -> Option<String> {
    let code = country_prefix(name).filter(|c| NAME_STOPWORDS.contains(&c.as_str()))?;
    Some(if code == "uk" { "gb".to_string() } else { code })
}

/// The country prefixes among `names`, most common first.
pub fn count_countries(names: &[String]) -> Vec<CountryCount> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for name in names {
        if let Some(code) = country_prefix(name) {
            *counts.entry(code.to_ascii_uppercase()).or_default() += 1;
        }
    }
    let mut out: Vec<CountryCount> = counts
        .into_iter()
        .map(|(code, count)| CountryCount { code, count })
        .collect();
    out.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.code.cmp(&b.code)));
    out
}

/// Status of every configured XMLTV source, in the configured order.
pub fn get_status() -> anyhow::Result<Vec<XmltvSourceStatus>> {
    let stored = settings::get_xmltv_status().unwrap_or_default();
    // The guides Xtream providers bring along, once they were asked for.
    let provided: Vec<XmltvSourceStatus> = sql::get_enabled_sources()?
        .into_iter()
        .filter(|source| source.source_type == source_type::XTREAM)
        .filter_map(|source| {
            stored
                .get(&format!("{PROVIDER_KEY}{}", source.id?))
                .cloned()
        })
        .collect();
    Ok(settings::get_xmltv_sources()?
        .into_iter()
        .map(|url| {
            stored.get(&url).cloned().unwrap_or(XmltvSourceStatus {
                url,
                ..Default::default()
            })
        })
        .chain(provided)
        .collect())
}

/// XMLTV channels for the "assign guide" search: ids or names containing the
/// query, those with upcoming programmes first.
pub fn search_channels(query: &str) -> anyhow::Result<Vec<XmltvChannelHit>> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let now = Utc::now().timestamp();
    let norm = normalize_name(query);
    let ids = sql::find_xmltv_channel_ids(query, &norm, 60)?;
    let mut hits = Vec::with_capacity(ids.len());
    for id in ids {
        // Counted per id (indexed), not for the whole guide per keystroke.
        let programmes = sql::count_xmltv_programmes(&id, now)?;
        let now_title = if programmes > 0 {
            sql::get_xmltv_now_title(&id, now)?
        } else {
            None
        };
        hits.push(XmltvChannelHit {
            id,
            programmes,
            now_title,
        });
    }
    // Stable: keeps the shorter-id-first order among equals.
    hits.sort_by_key(|h| h.programmes == 0);
    Ok(hits)
}

/// The country suffix of an XMLTV channel id ("KanalD.tr", "BBCOne.uk").
fn country_of_id(id: &str) -> Option<String> {
    let (_, suffix) = id.rsplit_once('.')?;
    if suffix.len() != 2 || !suffix.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    let code = suffix.to_ascii_lowercase();
    Some(if code == "uk" { "gb".to_string() } else { code })
}

/// Picks the XMLTV channel for a playlist channel matched by name, from
/// `(id, upcoming programme count)` candidates: ids without upcoming
/// programmes are dropped, an id from the name's country prefix wins (so
/// "TR: ATV" gets ATV.tr, not atv.de), then the id with the most programmes.
pub fn pick_channel(name: &str, candidates: Vec<(String, i64)>) -> Option<String> {
    let country = country_of_name(name);
    candidates
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .max_by(|(a_id, a_count), (b_id, b_count)| {
            let a_match = country.is_some() && country_of_id(a_id) == country;
            let b_match = country.is_some() && country_of_id(b_id) == country;
            a_match
                .cmp(&b_match)
                .then(a_count.cmp(b_count))
                // Deterministic among equals.
                .then(b_id.cmp(a_id))
        })
        .map(|(id, _)| id)
}

/// Parses an XMLTV timestamp into a unix timestamp.
/// Formats: `YYYYMMDDHHMMSS +ZZZZ`, `YYYYMMDDHHMMSS` (assumed UTC), and the
/// shorter `YYYYMMDDHHMM` variants.
fn parse_xmltv_time(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    let (datetime, offset) = match raw.split_once(' ') {
        Some((dt, off)) => (dt, Some(off)),
        None => (raw, None),
    };
    // Normalize to 14 digits (pad seconds if only minutes were given).
    let digits: String = datetime.chars().filter(|c| c.is_ascii_digit()).collect();
    let padded = match digits.len() {
        12 => format!("{digits}00"),
        14 => digits,
        _ => return None,
    };
    let naive = chrono::NaiveDateTime::parse_from_str(&padded, "%Y%m%d%H%M%S").ok()?;
    match offset.and_then(parse_offset) {
        Some(off) => off
            .from_local_datetime(&naive)
            .single()
            .map(|dt| dt.timestamp()),
        None => Some(Utc.from_utc_datetime(&naive).timestamp()),
    }
}

/// Parses a `+ZZZZ` / `-ZZZZ` XMLTV timezone offset.
fn parse_offset(off: &str) -> Option<FixedOffset> {
    let off = off.trim();
    let sign = match off.chars().next()? {
        '+' => 1,
        '-' => -1,
        _ => return None,
    };
    let digits: String = off.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() < 4 {
        return None;
    }
    let hours: i32 = digits[0..2].parse().ok()?;
    let mins: i32 = digits[2..4].parse().ok()?;
    FixedOffset::east_opt(sign * (hours * 3600 + mins * 60))
}

/// EPG entry helper used by the get_epg fallback: current + upcoming programmes
/// for a channel's XMLTV id, mapped to the shared EPG shape.
pub fn programmes_for_channel(epg_channel_id: &str, now: i64) -> Result<Vec<XmltvProgramme>> {
    let rows = sql::get_xmltv_programmes(epg_channel_id, now)?;
    let mut out = Vec::with_capacity(rows.len());
    for (start, end, title, desc) in rows {
        out.push(XmltvProgramme {
            start,
            end,
            title,
            description: desc.unwrap_or_default(),
        });
    }
    Ok(out)
}

pub struct XmltvProgramme {
    pub start: i64,
    pub end: i64,
    pub title: String,
    pub description: String,
}

impl XmltvProgramme {
    /// Also exposed for tests / callers that just want the raw timestamp.
    pub fn now_playing(&self, now: i64) -> bool {
        self.start <= now && now < self.end
    }
}

#[cfg(test)]
mod test_xmltv {
    use super::*;

    #[test]
    fn test_parse_time_with_offset() {
        // 2024-01-15 14:30:00 +0100 == 13:30:00 UTC
        let ts = parse_xmltv_time("20240115143000 +0100").unwrap();
        assert_eq!(
            ts,
            Utc.with_ymd_and_hms(2024, 1, 15, 13, 30, 0)
                .unwrap()
                .timestamp()
        );
    }

    #[test]
    fn test_parse_time_utc_and_no_offset() {
        let with = parse_xmltv_time("20240115143000 +0000").unwrap();
        let without = parse_xmltv_time("20240115143000").unwrap();
        assert_eq!(with, without);
        assert_eq!(
            with,
            Utc.with_ymd_and_hms(2024, 1, 15, 14, 30, 0)
                .unwrap()
                .timestamp()
        );
    }

    #[test]
    fn test_parse_minutes_only() {
        // 12-digit form (no seconds) should pad to :00
        let ts = parse_xmltv_time("202401151430 +0000").unwrap();
        assert_eq!(
            ts,
            Utc.with_ymd_and_hms(2024, 1, 15, 14, 30, 0)
                .unwrap()
                .timestamp()
        );
    }

    #[test]
    fn test_parse_xmltv_extracts_programmes_and_channels() {
        let xml = r#"<tv>
          <channel id="beINSPORTS1.tr"><display-name>TR - beIN SPORTS 1</display-name></channel>
          <programme start="20240115140000 +0000" stop="20240115150000 +0000" channel="beINSPORTS1.tr">
            <title>News</title><desc>Evening news</desc>
          </programme>
          <programme start="20200101000000 +0000" stop="20200101010000 +0000" channel="beINSPORTS1.tr">
            <title>Ancient</title>
          </programme>
        </tv>"#;
        let mut out = Vec::new();
        let mut channels = Vec::new();
        // cutoff in 2023 drops the 2020 programme.
        let cutoff = Utc
            .with_ymd_and_hms(2023, 1, 1, 0, 0, 0)
            .unwrap()
            .timestamp();
        let added = parse_xmltv(xml, cutoff, &mut out, &mut channels).unwrap();
        assert_eq!(added, 1);
        assert_eq!(out[0].0, "beINSPORTS1.tr");
        assert_eq!(out[0].3, "News");
        assert_eq!(out[0].4.as_deref(), Some("Evening news"));
        // Both the id and the display-name normalize to the same key -> one entry.
        assert!(channels.contains(&("beinsports1".to_string(), "beINSPORTS1.tr".to_string())));
    }

    #[test]
    fn test_country_prefix_and_counts() {
        assert_eq!(country_prefix("TR: Kanal D").as_deref(), Some("tr"));
        assert_eq!(country_prefix("[UK] - BBC One").as_deref(), Some("uk"));
        assert_eq!(country_prefix("[UK] BBC One").as_deref(), Some("uk"));
        assert_eq!(country_prefix("TV Asia"), None);
        assert_eq!(country_prefix("Al-Jazeera"), None);
        assert_eq!(country_prefix("TV - 1000"), None);
        assert_eq!(country_prefix("TR - ATV").as_deref(), Some("tr"));
        assert_eq!(country_prefix("TR- ATV").as_deref(), Some("tr"));
        assert_eq!(country_prefix("DE| ARD").as_deref(), Some("de"));
        assert_eq!(country_prefix("SD: beIN Sports 1"), None);
        assert_eq!(country_prefix("HD: beIN Sports 1"), None);
        assert_eq!(country_prefix("Kanal D"), None);
        let names: Vec<String> = ["TR: A", "TR: B", "DE: C", "tr | D", "E"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let counts = count_countries(&names);
        assert_eq!(counts.len(), 2);
        assert_eq!((counts[0].code.as_str(), counts[0].count), ("TR", 3));
        assert_eq!((counts[1].code.as_str(), counts[1].count), ("DE", 1));
    }

    #[test]
    fn test_pick_channel_prefers_country_then_programmes() {
        let c = |v: &[(&str, i64)]| -> Vec<(String, i64)> {
            v.iter().map(|(id, n)| (id.to_string(), *n)).collect()
        };
        let atv = c(&[("atv.de", 325), ("ATV.tr", 86), ("ATV.HD.tr", 22)]);
        assert_eq!(
            pick_channel("TR: ATV", atv.clone()).as_deref(),
            Some("ATV.tr")
        );
        assert_eq!(
            pick_channel("DE| ATV", atv.clone()).as_deref(),
            Some("atv.de")
        );
        // Without a country prefix the fullest guide wins.
        assert_eq!(pick_channel("ATV", atv).as_deref(), Some("atv.de"));
        // An id without upcoming programmes is never picked.
        let stale = c(&[("KanalD.tr", 0), ("KANAL.D.tr", 21)]);
        assert_eq!(
            pick_channel("TR: Kanal D", stale).as_deref(),
            Some("KANAL.D.tr")
        );
        assert_eq!(pick_channel("TR: Kanal D", c(&[("KanalD.tr", 0)])), None);
        // "UK" in a playlist means the "gb"/"uk" ids alike.
        let bbc = c(&[("BBCOne.us", 50), ("BBCOne.uk", 40)]);
        assert_eq!(
            pick_channel("UK: BBC One", bbc).as_deref(),
            Some("BBCOne.uk")
        );
    }

    #[test]
    fn test_normalize_name_matches_across_prefixes() {
        assert_eq!(normalize_name("SD: beIN Sports 1"), "beinsports1");
        assert_eq!(normalize_name("HD: beIN Sports 1"), "beinsports1");
        assert_eq!(normalize_name("TR - beIN SPORTS 1"), "beinsports1");
        assert_eq!(normalize_name("beINSPORTS1.tr"), "beinsports1");
        // Messy provider names: country prefix + quality + resolution token.
        assert_eq!(normalize_name("SY: beIN Sports 1 SD 576p1"), "beinsports1");
        assert_eq!(normalize_name("DE| beIN Sports 1 FHD 1080p"), "beinsports1");
        assert_eq!(normalize_name("Full HD: beIN Sports 1"), "beinsports1");
        // Accents fold, both in playlist names and guide display names.
        assert_eq!(
            normalize_name("TR: TH Türkhaber"),
            normalize_name("TH.Turkhaber.tr")
        );
        assert_eq!(normalize_name("TR: Sözcü TV"), "sozcu");
        assert_eq!(normalize_name("İZMİR TV"), "izmir");
        // "TV 5" is not just "5", and matches the id "TV5.tr".
        assert_eq!(normalize_name("TR: TV 5"), "tv5");
        assert_eq!(normalize_name("TV5.tr"), "tv5");
        assert_eq!(normalize_name("TR: TV8"), "tv8");
    }

    #[test]
    fn test_parse_references_cdata_and_missing_ends() {
        let xml = r#"<tv>
          <channel id="a&amp;e.de"><display-name>A &amp; E</display-name></channel>
          <programme start="20240115140000 +0000" channel="a&amp;e.de">
            <title>Tom &amp; Jerry &#8211; Pilot</title><desc><![CDATA[<b>Fun</b> & games]]></desc>
          </programme>
          <programme start="20240115144500 +0000" channel="a&amp;e.de">
            <title>Law & Order&nbsp;2</title>
          </programme>
        </tv>"#;
        let mut out = Vec::new();
        let mut channels = Vec::new();
        assert_eq!(parse_xmltv(xml, 0, &mut out, &mut channels).unwrap(), 2);
        assert_eq!(out[0].0, "a&e.de");
        assert_eq!(out[0].3, "Tom & Jerry \u{2013} Pilot");
        assert_eq!(out[0].4.as_deref(), Some("<b>Fun</b> & games"));
        assert_eq!(out[0].2, out[1].1);
        assert_eq!(out[1].3, "Law & Order&nbsp;2");
        assert_eq!(out[1].2 - out[1].1, DEFAULT_LENGTH_SECS);
    }

    #[test]
    fn test_find_by_other_names() {
        let guide = [
            ("daserste", "Das.Erste.de"),
            ("beinsports", "Beinsports.tr"),
            ("br", "BR.de"),
            ("mdrsachsen", "mdrsachsen.de"),
            ("sport", "sport.pl"),
        ];
        let find = |name: &str| {
            find_by_name(name, |key| {
                Ok(guide
                    .iter()
                    .filter(|(norm, _)| *norm == key)
                    .map(|(_, id)| (id.to_string(), 5))
                    .collect())
            })
            .unwrap()
        };
        assert_eq!(find("DE: ARD FHD").as_deref(), Some("Das.Erste.de"));
        assert_eq!(find("TR: beIN Sports 1").as_deref(), Some("Beinsports.tr"));
        assert_eq!(find("TR: beIN Sports 2"), None);
        assert_eq!(find("DE: BR HD").as_deref(), Some("BR.de"));
        assert_eq!(find("DE: BR Fernsehen").as_deref(), Some("BR.de"));
        assert_eq!(
            find("DE: MDR Fernsehen Sachsen").as_deref(),
            Some("mdrsachsen.de")
        );
        assert_eq!(find("ZT: beIN Sports 1").as_deref(), Some("Beinsports.tr"));
        // Not across a border.
        assert_eq!(find("DE: Sport 1"), None);
        assert_eq!(find("DE: "), None);
    }

    #[test]
    fn test_suggestions() {
        let suggester = Suggester::new(
            [
                ("skysportbundesliga1", "Sky.Sport.Bundesliga.1.de"),
                ("skysportbundesliga2", "Sky.Sport.Bundesliga.2.de"),
                ("kanalddrama", "kanalddrama.tr"),
            ]
            .into_iter()
            .map(|(n, i)| (n.to_string(), i.to_string())),
        );
        let found = suggester.suggest("DE: Sky Bundesliga 2", 3);
        assert_eq!(found[0], "Sky.Sport.Bundesliga.2.de");
        assert!(suggester.suggest("TR: Zarok", 3).is_empty());
    }
}
