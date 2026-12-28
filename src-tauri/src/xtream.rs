use crate::importer::{self, Import};
use crate::log;
use crate::media_type;
use crate::source_type;
use crate::sql;
use crate::sql::insert_season;
use crate::types::Channel;
use crate::types::EPG;
use crate::types::Season;
use crate::types::Source;
use crate::types::XtreamLogin;
use crate::types::XtreamStatus;
use crate::utils::api_client_builder;
use crate::utils::get_local_time;
use crate::utils::get_user_agent_from_source;
use crate::utils::list_client_builder;
use anyhow::anyhow;
use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use chrono::DateTime;
use chrono::Local;
use chrono::NaiveDateTime;
use futures::future::join_all;
use rusqlite::{Transaction, TransactionBehavior};
use serde::Deserialize;
use serde::Serialize;
use std::collections::HashMap;
use std::str::FromStr;
use tokio::join;
use url::Url;

const GET_LIVE_STREAMS: &str = "get_live_streams";
const GET_VODS: &str = "get_vod_streams";
const GET_SERIES: &str = "get_series";
const GET_SERIES_INFO: &str = "get_series_info";
const GET_SERIES_CATEGORIES: &str = "get_series_categories";
const GET_LIVE_STREAM_CATEGORIES: &str = "get_live_categories";
const GET_VOD_CATEGORIES: &str = "get_vod_categories";
const GET_EPG: &str = "get_simple_data_table";
const LIVE_STREAM_EXTENSION: &str = "ts";
const NO_SEASON_NUMBER: i64 = -9999;

#[derive(Serialize, Deserialize, Clone, Debug)]
struct XtreamStream {
    #[serde(default)]
    stream_id: serde_json::Value,
    name: Option<String>,
    #[serde(default)]
    category_id: serde_json::Value,
    stream_icon: Option<String>,
    #[serde(default)]
    series_id: serde_json::Value,
    cover: Option<String>,
    container_extension: Option<String>,
    #[serde(default)]
    tv_archive: serde_json::Value,
    #[serde(default)]
    epg_channel_id: Option<String>,
    /// Channel number; a number or a string depending on the panel.
    #[serde(default)]
    num: serde_json::Value,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
struct XtreamSeries {
    seasons: Vec<XtreamSeason>,
    episodes: HashMap<String, Vec<XtreamEpisode>>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct XtreamSeason {
    #[serde(default)]
    season_number: serde_json::Value,
    #[serde(default)]
    overview: Option<String>,
    #[serde(default)]
    cover: Option<String>,
    #[serde(default)]
    cover_tmdb: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct XtreamEpisode {
    id: serde_json::Value,
    title: String,
    container_extension: String,
    #[serde(default)]
    episode_num: serde_json::Value,
    #[serde(default)]
    season: serde_json::Value,
    #[serde(default)]
    info: serde_json::Value,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
struct XtreamEpisodeInfo {
    movie_image: Option<String>,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
struct XtreamCategory {
    #[serde(default)]
    category_id: serde_json::Value,
    category_name: String,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
struct XtreamEPG {
    epg_listings: Vec<XtreamEPGItem>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct XtreamEPGItem {
    id: serde_json::Value,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: String,
    start_timestamp: serde_json::Value,
    stop_timestamp: serde_json::Value,
    // Numbers on most panels, strings ("1") on others.
    #[serde(default)]
    now_playing: serde_json::Value,
    #[serde(default)]
    has_archive: serde_json::Value,
    #[serde(default)]
    start: String,
    #[serde(default)]
    end: String,
}

/// The Xtream login inside an M3U link of an Xtream server
/// (`http://host:port/get.php?username=u&password=p&type=m3u_plus`). Such a
/// source imports much better as Xtream: provider EPG, catch-up and series.
pub fn login_from_m3u_url(url: &str) -> Option<XtreamLogin> {
    let mut url = Url::parse(url.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let last = url.path_segments()?.next_back()?.to_ascii_lowercase();
    if last != "get.php" {
        return None;
    }
    let query = |key: &str| {
        url.query_pairs()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let username = query("username")?;
    let password = query("password")?;
    url.path_segments_mut().ok()?.pop().push("player_api.php");
    url.set_query(None);
    url.set_fragment(None);
    Some(XtreamLogin {
        url: url.to_string(),
        username,
        password,
    })
}

/// Re-imports an M3U link source of an Xtream server as an Xtream source.
/// Favorites, history, hidden and locked groups and scheduled recordings are
/// carried over by name, as on a refresh; the source only switches type once
/// the import worked.
pub async fn convert_from_m3u(source_id: i64) -> Result<()> {
    let source = sql::get_source_from_id(source_id)?;
    if source.source_type != source_type::M3U_LINK {
        anyhow::bail!("only M3U link sources can be converted");
    }
    let login = source
        .url
        .as_deref()
        .and_then(login_from_m3u_url)
        .context("the link contains no Xtream login")?;
    let converted = Source {
        source_type: source_type::XTREAM,
        url: Some(login.url),
        username: Some(login.username),
        password: Some(login.password),
        use_tvg_id: None,
        ..source
    };
    get_xtream(converted.clone(), true).await?;
    sql::convert_source_to_xtream(&converted)?;
    Ok(())
}

/// The provider's own XMLTV guide. Holds the login: never store or show it.
pub fn guide_url(source: &Source) -> Result<String> {
    let mut source = source.clone();
    let mut url = build_xtream_url(&mut source)?;
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("invalid source address"))?
        .pop()
        .push("xmltv.php");
    Ok(url.into())
}

fn build_xtream_url(source: &mut Source) -> Result<Url> {
    let mut url = Url::parse(&source.url.clone().context("Missing URL")?)?;
    source.url_origin = Some(
        Url::from_str(&source.url.clone().unwrap())?
            .origin()
            .ascii_serialization(),
    );
    url.query_pairs_mut()
        .append_pair(
            "username",
            &source.username.clone().context("Missing username")?,
        )
        .append_pair(
            "password",
            &source.password.clone().context("Missing password")?,
        );
    Ok(url)
}

pub async fn get_xtream(mut source: Source, wipe: bool) -> Result<()> {
    let url = build_xtream_url(&mut source)?;
    let user_agent = get_user_agent_from_source(&source)?;
    let mut account = source.clone();
    let (live, live_cats, vods, vods_cats, series, series_cats, status) = join!(
        get_xtream_http_data::<Vec<XtreamStream>>(url.clone(), GET_LIVE_STREAMS, &user_agent),
        get_xtream_http_data::<Vec<XtreamCategory>>(
            url.clone(),
            GET_LIVE_STREAM_CATEGORIES,
            &user_agent
        ),
        get_xtream_http_data::<Vec<XtreamStream>>(url.clone(), GET_VODS, &user_agent),
        get_xtream_http_data::<Vec<XtreamCategory>>(url.clone(), GET_VOD_CATEGORIES, &user_agent),
        get_xtream_http_data::<Vec<XtreamStream>>(url.clone(), GET_SERIES, &user_agent),
        get_xtream_http_data::<Vec<XtreamCategory>>(
            url.clone(),
            GET_SERIES_CATEGORIES,
            &user_agent
        ),
        get_status(&mut account),
    );
    // Only for the stream limit: without it the last known one stays.
    let streams = status
        .map(|status| provider_streams(&status))
        .inspect_err(|e| log::log(format!("stream limit of the provider: {e:?}")))
        .ok();
    // The inserts run for seconds on large providers; keep them off the
    // async runtime's worker threads.
    tokio::task::spawn_blocking(move || {
        store_xtream(
            source,
            wipe,
            live,
            live_cats,
            vods,
            vods_cats,
            series,
            series_cats,
            streams,
        )
    })
    .await?
}

type Fetched<T> = Result<Vec<T>>;

#[allow(clippy::too_many_arguments)]
fn store_xtream(
    mut source: Source,
    wipe: bool,
    live: Fetched<XtreamStream>,
    live_cats: Fetched<XtreamCategory>,
    vods: Fetched<XtreamStream>,
    vods_cats: Fetched<XtreamCategory>,
    series: Fetched<XtreamStream>,
    series_cats: Fetched<XtreamCategory>,
    streams: Option<Option<u8>>,
) -> Result<()> {
    let _import = importer::lock();
    let mut sql = sql::get_conn()?;
    let tx = sql.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !wipe {
        source.id = Some(sql::create_or_find_source_by_name(&tx, &source)?);
    }
    if let Some(streams) = streams {
        sql::set_provider_streams(&tx, source.id.context("no source id")?, streams)?;
    }
    let mut import = Import::begin(&tx, source.id.context("no source id")?)?;
    // On a refresh, losing a type that has channels to a failed request would
    // delete them together with their favorites and history, so any such
    // failure aborts the whole refresh (dropping `tx` rolls it back).
    let existing_types: Vec<u8> = [media_type::LIVESTREAM, media_type::MOVIE, media_type::SERIE]
        .into_iter()
        .filter(|t| wipe && import.had(*t))
        .collect();
    let mut failed: Vec<u8> = Vec::new();
    for (stream_type, streams, categories) in [
        (media_type::LIVESTREAM, live, live_cats),
        (media_type::MOVIE, vods, vods_cats),
        (media_type::SERIE, series, series_cats),
    ] {
        let result = streams
            .and_then(|streams| {
                process_xtream(
                    &mut import,
                    streams,
                    categories?,
                    &source,
                    stream_type,
                    wipe,
                )
            })
            .with_context(|| format!("Failed to process entries of type {stream_type}"));
        if let Err(e) = result {
            log::log(format!("{e:?}"));
            failed.push(stream_type);
        }
    }
    if let Some(reason) = xtream_failure(&failed, &existing_types) {
        return Err(anyhow::anyhow!(reason));
    }
    if wipe {
        import.finish_refresh(true, crate::parental::has_pin()?)?;
    }
    sql::analyze(&tx)?;
    tx.commit()?;
    Ok(())
}

/// Decides whether a refresh with the given failed media types must be rolled
/// back. A provider that simply offers no series is fine; a timeout on a
/// category the source already has would wipe it, so that aborts.
fn xtream_failure(failed: &[u8], existing: &[u8]) -> Option<&'static str> {
    if failed.len() >= 3 {
        return Some("All Xtream requests failed");
    }
    if failed.iter().any(|t| existing.contains(t)) {
        return Some("Some Xtream requests failed, keeping the previous channel list");
    }
    None
}

async fn get_xtream_http_data<T>(mut url: Url, action: &str, user_agent: &String) -> Result<T>
where
    T: serde::de::DeserializeOwned,
{
    // Full channel/VOD/series lists can be very large on some providers: no
    // limit on the whole transfer, only on how long the server sends nothing.
    let client = list_client_builder().user_agent(user_agent).build()?;
    url.query_pairs_mut().append_pair("action", action);
    let data = client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .json::<T>()
        .await?;
    Ok(data)
}

fn process_xtream(
    import: &mut Import,
    streams: Vec<XtreamStream>,
    cats: Vec<XtreamCategory>,
    source: &Source,
    stream_type: u8,
    refresh: bool,
) -> Result<()> {
    // Without its categories every channel would lose its group, and the
    // hidden and locked ones with it.
    if refresh && cats.is_empty() && !streams.is_empty() && import.had_groups(stream_type)? {
        return Err(anyhow::anyhow!("The provider sent no categories"));
    }
    let cats: HashMap<String, String> = cats
        .into_iter()
        .filter_map(|f| {
            let category_id = get_serde_json_string(&f.category_id);
            category_id.map(|cid| (cid, f.category_name))
        })
        .collect();
    for live in streams {
        let category_name = get_cat_name(&cats, get_serde_json_string(&live.category_id));
        convert_xtream_live_to_channel(live, source, stream_type, category_name)
            .and_then(|channel| import.add(channel, None))
            .map(|_| ())
            .unwrap_or_else(|e| log::log(format!("{:?}", e)));
    }
    Ok(())
}

fn get_cat_name(cats: &HashMap<String, String>, category_id: Option<String>) -> Option<String> {
    category_id.as_ref()?;
    cats.get(&category_id.unwrap()).map(|t| t.to_string())
}

fn convert_xtream_live_to_channel(
    stream: XtreamStream,
    source: &Source,
    stream_type: u8,
    category_name: Option<String>,
) -> Result<Channel> {
    let stream_id = get_serde_json_u64(&stream.stream_id);
    let number = if stream_type == media_type::LIVESTREAM {
        get_serde_json_u64(&stream.num).and_then(|n| i64::try_from(n).ok())
    } else {
        None
    };
    Ok(Channel {
        number,
        watch_position: None,
        watch_duration: None,
        watch_finished: None,
        id: None,
        group: category_name.map(|x| x.trim().to_string()),
        image: stream
            .stream_icon
            .or(stream.cover)
            .map(|x| x.trim().to_string()),
        media_type: stream_type,
        name: stream.name.context("No name")?.trim().to_string(),
        source_id: source.id,
        url: if stream_type == media_type::SERIE {
            get_serde_json_string(&stream.series_id)
        } else {
            Some(get_url(
                stream_id.context("missing stream id")?.to_string(),
                source,
                stream_type,
                stream.container_extension,
            )?)
        },
        stream_id,
        favorite: false,
        group_id: None,
        series_id: None,
        tv_archive: get_serde_json_u64(&stream.tv_archive).map(|x| x == 1),
        season_id: None,
        episode_num: None,
        hidden: Some(false),
        epg_channel_id: stream
            .epg_channel_id
            .filter(|x| !x.trim().is_empty())
            .map(|x| x.trim().to_string()),
    })
}

/// Path segments stored in place of the login in Xtream stream URLs. The
/// database (and with it backups and exports) never holds the credentials;
/// [`resolve_url`] puts them in when a stream is actually opened.
pub const USER_TOKEN: &str = "__streameo_user__";
pub const PASS_TOKEN: &str = "__streameo_pass__";

fn get_url(
    stream_id: String,
    source: &Source,
    stream_type: u8,
    extension: Option<String>,
) -> Result<String> {
    let mut url = Url::parse(source.url_origin.as_deref().context("no origin")?)?;
    url.path_segments_mut()
        .map_err(|_| anyhow!("Can't mutate url"))?
        .pop_if_empty()
        .push(&get_media_type_string(stream_type)?)
        .push(USER_TOKEN)
        .push(PASS_TOKEN)
        .push(&format!(
            "{}.{}",
            stream_id,
            extension.unwrap_or(LIVE_STREAM_EXTENSION.to_string())
        ));
    Ok(url.to_string())
}

/// Whether a stored URL still needs the login put in.
pub fn has_tokens(url: &str) -> bool {
    url.contains(USER_TOKEN) || url.contains(PASS_TOKEN)
}

/// One percent-encoded path segment, so a password containing `/`, `#` or
/// `?` cannot break the stream URL.
fn path_segment(value: &str) -> Result<String> {
    let mut url = Url::parse("http://localhost/")?;
    url.path_segments_mut()
        .map_err(|_| anyhow!("Can't mutate url"))?
        .pop_if_empty()
        .push(value);
    Ok(url.path().trim_start_matches('/').to_string())
}

/// The playable URL of a stored stream URL: the login of `source` in place of
/// [`USER_TOKEN`] / [`PASS_TOKEN`]. URLs without tokens come back unchanged.
pub fn resolve_url(url: &str, source: &Source) -> Result<String> {
    if !has_tokens(url) {
        return Ok(url.to_string());
    }
    let user = path_segment(source.username.as_deref().context("no username")?)?;
    let pass = path_segment(source.password.as_deref().context("no password")?)?;
    Ok(url
        .replace(&format!("/{USER_TOKEN}/"), &format!("/{user}/"))
        .replace(&format!("/{PASS_TOKEN}/"), &format!("/{pass}/")))
}

/// The playable URL of a channel, with the login of its source put in.
pub fn stream_url(channel: &Channel) -> Result<String> {
    let url = channel.url.as_deref().context("no url")?;
    if !has_tokens(url) {
        return Ok(url.to_string());
    }
    let source = sql::get_source_from_id(channel.source_id.context("no source")?)?;
    resolve_url(url, &source)
}

/// Settings key set once the stored Xtream URLs no longer hold the login.
const URL_CREDENTIALS_MIGRATED: &str = "xtreamUrlTokens";

/// Replaces the login in the stored URLs of Xtream sources imported before
/// [`USER_TOKEN`] existed. Runs once (after the keychain migration, so the
/// password is readable either way); a refresh would fix them too.
pub fn migrate_url_credentials() {
    let run = || -> Result<()> {
        if sql::get_settings()?.contains_key(URL_CREDENTIALS_MIGRATED) {
            return Ok(());
        }
        let mut complete = true;
        for source in sql::get_sources()? {
            if source.source_type != source_type::XTREAM {
                continue;
            }
            let (Some(id), Some(user), Some(pass)) = (
                source.id,
                source.username.as_deref().filter(|u| !u.is_empty()),
                source
                    .password
                    .as_deref()
                    .filter(|p| !p.is_empty() && *p != crate::credentials::KEYCHAIN_PLACEHOLDER),
            ) else {
                // Login not readable now (keychain locked?): try next start.
                complete = false;
                continue;
            };
            let tokens = format!("/{USER_TOKEN}/{PASS_TOKEN}/");
            // Percent-encoded as get_url builds them, and raw as older
            // versions stored them.
            let encoded = format!("/{}/{}/", path_segment(user)?, path_segment(pass)?);
            let raw = format!("/{user}/{pass}/");
            let mut changed = sql::replace_in_channel_urls(id, &encoded, &tokens)?;
            if raw != encoded {
                changed += sql::replace_in_channel_urls(id, &raw, &tokens)?;
            }
            log::info(format!(
                "Removed the login from {changed} stream URLs of source {id}"
            ));
        }
        if !complete {
            return Ok(());
        }
        sql::update_settings(HashMap::from([(
            URL_CREDENTIALS_MIGRATED.to_string(),
            Some("1".to_string()),
        )]))?;
        Ok(())
    };
    if let Err(e) = run() {
        log::log(format!("{:?}", e.context("stream URL login migration")));
    }
}

fn get_media_type_string(stream_type: u8) -> Result<String> {
    match stream_type {
        media_type::LIVESTREAM => Ok("live".to_string()),
        media_type::MOVIE => Ok("movie".to_string()),
        media_type::SERIE => Ok("series".to_string()),
        _ => Err(anyhow!("Invalid stream_type")),
    }
}

pub async fn get_episodes(channel: Channel) -> Result<()> {
    let series_id = channel.url.context("no url")?.parse()?;
    if sql::series_has_episodes(series_id, channel.source_id.context("no source id")?)
        .unwrap_or_else(|e| {
            log::log(format!("{:?}", e));
            false
        })
    {
        return Ok(());
    }
    let mut source = sql::get_source_from_id(channel.source_id.context("no source id")?)?;
    let mut url = build_xtream_url(&mut source)?;
    let user_agent = get_user_agent_from_source(&source)?;
    url.query_pairs_mut()
        .append_pair("series_id", &series_id.to_string());
    let mut series =
        get_xtream_http_data::<XtreamSeries>(url, GET_SERIES_INFO, &user_agent).await?;
    let mut episodes: Vec<XtreamEpisode> = series.episodes.into_values().flatten().collect();
    series
        .seasons
        .sort_by_key(|f| get_serde_json_i64(&f.season_number));
    let seasons: HashMap<i64, XtreamSeason> = series
        .seasons
        .iter()
        .filter_map(|x| get_serde_json_i64(&x.season_number).map(|y| (y, x.clone())))
        .collect();
    episodes.sort_by(|a, b| {
        get_serde_json_u64(&a.season)
            .cmp(&get_serde_json_u64(&b.season))
            .then_with(|| {
                get_serde_json_u64(&a.episode_num).cmp(&get_serde_json_u64(&b.episode_num))
            })
    });
    insert_episodes(&source, seasons, episodes, series_id, channel.image)?;
    Ok(())
}

fn insert_episodes(
    source: &Source,
    seasons: HashMap<i64, XtreamSeason>,
    episodes: Vec<XtreamEpisode>,
    series_id: u64,
    default_season_image: Option<String>,
) -> Result<()> {
    let mut seasons_db: HashMap<i64, i64> = HashMap::new();
    sql::do_tx(|tx| {
        for episode in episodes {
            match insert_episode(
                episode.clone(),
                source,
                tx,
                &mut seasons_db,
                &seasons,
                series_id,
                default_season_image.clone(),
            )
            .with_context(|| format!("Failed to insert episode {:?}", episode))
            {
                Ok(_) => (),
                Err(e) => {
                    log::log(format!("{:?}", e));
                    continue;
                }
            }
        }
        sql::set_series_loaded(tx, series_id, source.id.context("no source id")?)
    })
}

fn insert_episode(
    episode: XtreamEpisode,
    source: &Source,
    tx: &Transaction,
    seasons_db: &mut HashMap<i64, i64>,
    seasons: &HashMap<i64, XtreamSeason>,
    series_id: u64,
    default_season_image: Option<String>,
) -> Result<()> {
    let season_number = get_serde_json_i64(&episode.season).unwrap_or(NO_SEASON_NUMBER);
    let season_id = seasons_db.get(&season_number);
    let season_id: i64 = match season_id {
        Some(s) => *s,
        None => {
            let season = seasons
                .get(&season_number)
                .and_then(|f| {
                    xtream_season_to_season(f.clone(), source.id.unwrap(), series_id)
                        .with_context(|| "Failed to convert XtreamSeason to Season")
                        .inspect_err(|e| log::log(format!("{}", e)))
                        .ok()
                })
                .unwrap_or_else(|| {
                    create_makeshift_season(
                        season_number,
                        series_id,
                        source.id.unwrap(),
                        default_season_image,
                    )
                });
            let id = insert_season(tx, season)?;
            seasons_db.insert(season_number, id);
            id
        }
    };
    let episode = episode_to_channel(episode, source, series_id, season_id)?;
    sql::insert_channel(tx, episode)?;
    Ok(())
}

fn create_makeshift_season(
    number: i64,
    series_id: u64,
    source_id: i64,
    image: Option<String>,
) -> Season {
    Season {
        name: match number == NO_SEASON_NUMBER {
            true => "Uncategorized".to_string(),
            false => format!("Season {number}"),
        },
        series_id,
        season_number: number,
        source_id,
        image,
        ..Default::default()
    }
}

fn get_serde_json_string(value: &serde_json::Value) -> Option<String> {
    value
        .as_str()
        .map(|cid| cid.to_string())
        .or_else(|| value.as_u64().map(|cid| cid.to_string()))
        .map(|cid| cid.trim().to_string())
}

/// Xtream sends EPG texts base64-encoded. Invalid UTF-8 is decoded lossily and
/// text that is not base64 at all is shown as it is.
fn decode_epg_text(text: &str) -> String {
    match BASE64_STANDARD.decode(text.trim()) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => text.to_string(),
    }
}

fn get_serde_json_u64(value: &serde_json::Value) -> Option<u64> {
    value
        .as_str()
        .and_then(|val| val.trim().parse::<u64>().ok())
        .or_else(|| value.as_u64())
}

fn get_serde_json_i64(value: &serde_json::Value) -> Option<i64> {
    value
        .as_str()
        .and_then(|val| val.trim().parse::<i64>().ok())
        .or_else(|| value.as_i64())
}

fn xtream_season_to_season(season: XtreamSeason, source_id: i64, series_id: u64) -> Result<Season> {
    let season_number = get_serde_json_i64(&season.season_number).context("no season number")?;
    Ok(Season {
        season_number,
        series_id,
        source_id,
        image: season.cover_tmdb.or(season.cover).or(season.overview),
        name: format!("Season {season_number}"),
        ..Default::default()
    })
}

fn episode_to_channel(
    episode: XtreamEpisode,
    source: &Source,
    series_id: u64,
    season_id: i64,
) -> Result<Channel> {
    Ok(Channel {
        number: None,
        watch_position: None,
        watch_duration: None,
        watch_finished: None,
        id: None,
        group: None,
        image: serde_json::from_value::<XtreamEpisodeInfo>(episode.info)
            .map(|e| e.movie_image)
            .unwrap_or_default(),
        media_type: media_type::MOVIE,
        name: episode.title.trim().to_string(),
        source_id: source.id,
        url: Some(get_url(
            get_serde_json_string(&episode.id).context("no id")?,
            source,
            media_type::SERIE,
            Some(episode.container_extension),
        )?),
        series_id: Some(series_id),
        episode_num: get_serde_json_i64(&episode.episode_num),
        season_id: Some(season_id),
        stream_id: None,
        group_id: None,
        favorite: false,
        tv_archive: None,
        hidden: Some(false),
        epg_channel_id: None,
    })
}

pub async fn get_epg(channel: Channel) -> Result<Vec<EPG>> {
    let mut source = sql::get_source_from_id(channel.source_id.context("no source id")?)?;
    let mut url = build_xtream_url(&mut source)?;
    let user_agent = get_user_agent_from_source(&source)?;
    let stream_id = channel.stream_id.context("No stream id")?.to_string();
    url.query_pairs_mut().append_pair("stream_id", &stream_id);
    let epg: XtreamEPG = get_xtream_http_data(url, GET_EPG, &user_agent).await?;
    let url = get_timeshift_url_base(&source)?;
    let current_time = Local::now();
    let mut otv_epgs = Vec::new();
    let mut skipped = 0;
    for item in epg.epg_listings {
        // One malformed listing used to discard the whole guide.
        match xtream_epg_to_epg(item, &url, &stream_id) {
            Ok(item) => {
                if is_valid_epg(&item, &current_time)? {
                    otv_epgs.push(item);
                }
            }
            Err(_) => skipped += 1,
        }
    }
    if skipped > 0 {
        log::warn(format!("Xtream EPG: skipped {skipped} malformed listings"));
    }
    Ok(otv_epgs)
}

fn is_valid_epg(epg: &EPG, now: &DateTime<Local>) -> Result<bool> {
    let epg_start_local = crate::utils::get_local_time(epg.start_timestamp)?;
    Ok(epg_start_local >= *now || epg.has_archive || epg.now_playing)
}

fn xtream_epg_to_epg(epg: XtreamEPGItem, url: &Url, stream_id: &str) -> Result<EPG> {
    let start_timestamp =
        get_serde_json_i64(&epg.start_timestamp).context("no valid start timestamp")?;
    let end_timestamp =
        get_serde_json_i64(&epg.stop_timestamp).context("no valid end timestamp")?;
    Ok(EPG {
        epg_id: get_serde_json_string(&epg.id).context("no epg id")?,
        title: decode_epg_text(&epg.title),
        description: decode_epg_text(&epg.description),
        start_time: get_local_time(start_timestamp)?
            .format("%B %d, %H:%M")
            .to_string(),
        end_time: get_local_time(end_timestamp)?
            .format("%B %d, %H:%M")
            .to_string(),
        start_timestamp,
        end_timestamp,
        timeshift_url: if get_serde_json_u64(&epg.has_archive) == Some(1) {
            Some(get_timeshift_url(
                url.clone(),
                epg.start,
                epg.end,
                stream_id,
            )?)
        } else {
            None
        },
        has_archive: get_serde_json_u64(&epg.has_archive) == Some(1),
        now_playing: get_serde_json_u64(&epg.now_playing) == Some(1),
    })
}

fn get_timeshift_url_base(source: &Source) -> Result<Url> {
    let mut url = Url::parse(source.url_origin.as_ref().context("no origin")?)?;
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("Can't mutate url"))?
        .extend(&["streaming", "timeshift.php"]);
    url.query_pairs_mut()
        .append_pair("username", source.username.as_ref().context("no username")?)
        .append_pair("password", source.password.as_ref().context("no password")?);
    Ok(url)
}

fn get_timeshift_url(mut url: Url, start: String, end: String, stream_id: &str) -> Result<String> {
    let start = NaiveDateTime::parse_from_str(&start, "%Y-%m-%d %H:%M:%S")?;
    let duration = NaiveDateTime::parse_from_str(&end, "%Y-%m-%d %H:%M:%S")?
        .signed_duration_since(start)
        .num_minutes()
        .to_string();
    let start = start.format("%Y-%m-%d:%H-%M").to_string();
    url.query_pairs_mut()
        .append_pair("stream", stream_id)
        .append_pair("start", &start)
        .append_pair("duration", &duration);
    Ok(url.to_string())
}

/// Logs in once without importing anything, for the "test connection" button.
pub async fn check(mut source: Source) -> Result<()> {
    let url = build_xtream_url(&mut source)?;
    let user_agent = get_user_agent_from_source(&source)?;
    let client = api_client_builder().user_agent(user_agent).build()?;
    let response = client.get(url).send().await?.error_for_status()?;
    let value: serde_json::Value = response
        .json()
        .await
        .context("The server did not answer like an Xtream Codes server")?;
    let user_info = value
        .get("user_info")
        .context("The server did not answer like an Xtream Codes server")?;
    let auth = user_info.get("auth").and_then(|a| {
        a.as_u64()
            .or_else(|| a.as_str().and_then(|s| s.parse().ok()))
    });
    if auth == Some(0) {
        bail!("The provider rejected the username or password");
    }
    Ok(())
}

/// The connections of the account; None when the provider does not say (some
/// send 0).
fn provider_streams(status: &XtreamStatus) -> Option<u8> {
    get_serde_json_i64(&status.user_info.max_connections)
        .filter(|n| *n > 0)
        .map(|n| n.min(i64::from(u8::MAX)) as u8)
}

async fn get_status(source: &mut Source) -> Result<XtreamStatus> {
    let url = build_xtream_url(source)?;
    let user_agent = get_user_agent_from_source(source)?;
    let client = api_client_builder().user_agent(user_agent).build()?;
    let response = client.get(url).send().await;
    // Its address has the login in it.
    let response = response.map_err(|e| e.without_url())?;
    let data = response.json::<XtreamStatus>().await;
    data.map_err(|e| e.without_url().into())
}

pub async fn get_all_expiries() -> Result<HashMap<i64, i64>> {
    let mut sources = sql::get_sources_by_type(source_type::XTREAM)?;
    let to_await = sources
        .iter_mut()
        .map(|source| async { Ok((source.id.context("no id")?, get_status(source).await?)) });
    let results: Vec<std::result::Result<(i64, XtreamStatus), anyhow::Error>> =
        join_all(to_await).await;
    let statuses: HashMap<i64, i64> = results
        .into_iter()
        .flatten()
        .filter_map(|(id, status)| {
            let exp_date = get_serde_json_i64(&status.user_info.exp_date)?;
            Some((id, exp_date))
        })
        .collect();
    Ok(statuses)
}

#[cfg(test)]
mod test_stream_url_tokens {
    use super::*;

    fn source() -> Source {
        Source {
            id: Some(1),
            name: "s".to_string(),
            url: Some("http://example.com:8080/player_api.php".to_string()),
            url_origin: Some("http://example.com:8080".to_string()),
            username: Some("user".to_string()),
            password: Some("p/ss#?".to_string()),
            source_type: source_type::XTREAM,
            use_tvg_id: None,
            enabled: true,
            user_agent: None,
            max_streams: None,
            provider_streams: None,
            stream_user_agent: None,
            last_updated: None,
        }
    }

    #[test]
    fn test_stored_url_has_no_login() {
        let url = get_url("42".to_string(), &source(), media_type::LIVESTREAM, None).unwrap();
        assert_eq!(
            url,
            format!("http://example.com:8080/live/{USER_TOKEN}/{PASS_TOKEN}/42.ts")
        );
        assert!(!url.contains("user") || url.contains(USER_TOKEN));
        assert!(!url.contains("p%2Fss"));
    }

    #[test]
    fn test_resolve_puts_the_encoded_login_in() {
        let stored = get_url(
            "7".to_string(),
            &source(),
            media_type::MOVIE,
            Some("mkv".into()),
        )
        .unwrap();
        assert_eq!(
            resolve_url(&stored, &source()).unwrap(),
            "http://example.com:8080/movie/user/p%2Fss%23%3F/7.mkv"
        );
        // Timeshift and custom URLs have no tokens and stay as they are.
        let plain = "http://example.com/streaming/timeshift.php?username=u&password=p";
        assert_eq!(resolve_url(plain, &source()).unwrap(), plain);
    }
}

#[cfg(test)]
mod test_provider_streams {
    use super::provider_streams;

    fn streams(user_info: serde_json::Value) -> Option<u8> {
        provider_streams(
            &serde_json::from_value(serde_json::json!({"user_info": user_info})).unwrap(),
        )
    }

    #[test]
    fn test_stream_limit_of_the_provider() {
        use serde_json::json;
        assert_eq!(streams(json!({"max_connections": "2"})), Some(2));
        assert_eq!(
            streams(json!({"max_connections": 3, "exp_date": null})),
            Some(3)
        );
        assert_eq!(streams(json!({"max_connections": "0"})), None);
        assert_eq!(streams(json!({"max_connections": 9999})), Some(255));
        assert_eq!(streams(json!({"exp_date": "1"})), None);
    }
}

#[cfg(test)]
mod test_xtream_login {
    use super::login_from_m3u_url;

    #[test]
    fn test_login_from_get_php_link() {
        let login = login_from_m3u_url(
            "http://example.com:8080/get.php?username=u1&password=p%402&type=m3u_plus&output=ts",
        )
        .unwrap();
        assert_eq!(login.url, "http://example.com:8080/player_api.php");
        assert_eq!(login.username, "u1");
        assert_eq!(login.password, "p@2");
        // A path prefix before get.php is kept.
        let login = login_from_m3u_url("https://h.tv/iptv/GET.PHP?username=a&password=b").unwrap();
        assert_eq!(login.url, "https://h.tv/iptv/player_api.php");
    }

    #[test]
    fn test_other_links_are_not_xtream() {
        assert!(login_from_m3u_url("http://example.com/playlist.m3u").is_none());
        assert!(login_from_m3u_url("http://example.com/get.php?username=u").is_none());
        assert!(login_from_m3u_url("http://example.com/get.php?username=&password=p").is_none());
        assert!(login_from_m3u_url("file:///C:/get.php?username=u&password=p").is_none());
        assert!(login_from_m3u_url("not a url").is_none());
    }
}

#[cfg(test)]
mod test_xtream_failure {
    use super::xtream_failure;
    use crate::media_type::{LIVESTREAM, MOVIE, SERIE};

    #[test]
    fn test_missing_series_on_a_source_without_series_is_fine() {
        assert!(xtream_failure(&[SERIE], &[LIVESTREAM, MOVIE]).is_none());
    }

    #[test]
    fn test_failed_live_on_a_source_with_live_aborts() {
        assert!(xtream_failure(&[LIVESTREAM], &[LIVESTREAM, MOVIE]).is_some());
    }

    #[test]
    fn test_everything_failed_aborts_even_on_first_import() {
        assert!(xtream_failure(&[LIVESTREAM, MOVIE, SERIE], &[]).is_some());
    }

    #[test]
    fn test_first_import_tolerates_partial_failure() {
        assert!(xtream_failure(&[MOVIE], &[]).is_none());
    }
}
