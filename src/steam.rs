//! Reads the library from Steam's local files and, optionally, the Web API.

use crate::vdf::{self, Node};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const STEAM_DIRS: [&str; 3] = [
    ".local/share/Steam",
    ".steam/steam",
    ".var/app/com.valvesoftware.Steam/.local/share/Steam",
];
const STEAMID64_BASE: u64 = 76561197960265728;
const APPINFO_MAGIC_V29: u32 = 0x07564429;
/// Since late 2026 Steam splits appinfo into appcache/appinfo/appinfo_00.vdf … appinfo_ff.vdf.
const APPINFO_MAGIC_SHARD: u32 = 0x0756442a;
const OWNED_GAMES_URL: &str = "https://api.steampowered.com/IPlayerService/GetOwnedGames/v1/";
/// Steam writes small placeholder timestamps (e.g. 86400) for apps it never tracked.
const MIN_REAL_TIMESTAMP: u64 = 10 * 86400;

/// How a game relates to Linux, going by what Steam says about it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Platform {
    /// Steam lists no OS. Also games missing from appinfo, since nothing is known about them.
    #[default]
    NoOsListed,
    Linux,
    /// Doesn't list Linux, but Valve rates it Playable or Verified on SteamOS.
    Proton,
    /// Doesn't list Linux, and Valve hasn't rated it.
    Unrated,
    /// Valve marks it Unsupported on SteamOS, whatever OS it lists. Usually its anti-cheat.
    Unsupported,
}

/// What Steam says about the systems a game runs on.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GameOs {
    pub platform: Platform,
    pub windows: bool,
    pub macos: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Game {
    pub appid: u32,
    pub name: String,
    pub minutes: u64,
    pub last_played: u64,
    pub installed: bool,
    pub os: GameOs,
}

pub struct Library {
    pub games: Vec<Game>,
    pub steam_dir: PathBuf,
    /// Why the library is less complete than it could be, if it is.
    pub warning: Option<String>,
}

type AppInfo = HashMap<u32, (String, String, GameOs)>;
type Stats = HashMap<u32, (u64, u64)>;
type Owned = HashMap<u32, (String, u64, u64)>;

pub fn find_steam_dir(override_dir: Option<&Path>) -> Result<PathBuf, String> {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let candidates: Vec<PathBuf> = match override_dir {
        Some(dir) => vec![dir.to_path_buf()],
        None => STEAM_DIRS.iter().map(|d| home.join(d)).collect(),
    };
    candidates
        .iter()
        .find(|dir| dir.join("config/loginusers.vdf").is_file())
        .map(|dir| dir.canonicalize().unwrap_or_else(|_| dir.clone()))
        .ok_or_else(|| {
            "Steam wasn't found. If it's in an unusual place, start the app with --steam-dir <path>.".to_string()
        })
}

fn load_vdf(path: &Path) -> Result<Node, String> {
    let bytes = fs::read(path).map_err(|e| format!("Couldn't read {}: {e}", path.display()))?;
    Ok(vdf::parse(&String::from_utf8_lossy(&bytes)))
}

/// The SteamID64 of the most recently logged in account.
pub fn active_steamid(steam_dir: &Path) -> Result<u64, String> {
    let doc = load_vdf(&steam_dir.join("config/loginusers.vdf"))?;
    let users = doc.get("users").map(Node::entries).unwrap_or_default();
    let timestamp = |user: &Node| user.str("Timestamp").and_then(|t| t.parse::<u64>().ok()).unwrap_or(0);
    users
        .iter()
        .find(|(_, user)| user.str("MostRecent") == Some("1"))
        .or_else(|| users.iter().max_by_key(|(_, user)| timestamp(user)))
        .and_then(|(id, _)| id.parse().ok())
        .ok_or_else(|| "No Steam account has logged in on this computer yet.".to_string())
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let bytes = self.data.get(self.pos..self.pos.checked_add(n)?)?;
        self.pos += n;
        Some(bytes)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn u32(&mut self) -> Option<u32> {
        self.take(4).map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    }

    fn cstr(&mut self) -> Option<String> {
        let rest = self.data.get(self.pos..)?;
        let len = rest.iter().position(|&b| b == 0)?;
        self.pos += len + 1;
        Some(String::from_utf8_lossy(&rest[..len]).into_owned())
    }

    /// One binary KeyValues map. Integers become strings, like in the text format.
    /// Other numbers aren't needed, so they become empty strings.
    fn node(&mut self, strings: &[&[u8]], depth: u32) -> Option<Node> {
        if depth > 64 {
            return None;
        }
        let mut entries = Vec::new();
        loop {
            let kind = self.u8()?;
            if kind == 8 {
                return Some(Node::Map(entries));
            }
            let key = strings.get(self.u32()? as usize)?;
            let value = match kind {
                0 => self.node(strings, depth + 1)?,
                1 => Node::Str(self.cstr()?),
                2 => Node::Str(i32::from_le_bytes(self.take(4)?.try_into().unwrap()).to_string()),
                3 | 4 | 6 => {
                    self.take(4)?;
                    Node::Str(String::new())
                }
                7 | 10 => {
                    self.take(8)?;
                    Node::Str(String::new())
                }
                _ => return None,
            };
            entries.push((String::from_utf8_lossy(key).into_owned(), value));
        }
    }
}

/// `oslist` is like "windows,linux". `steamos` is Valve's rating, where 1 is Unsupported,
/// 2 Playable and 3 Verified. An explicit Unsupported outranks a listed OS.
fn classify_os(oslist: &str, steamos: Option<&str>) -> GameOs {
    let lists = |name: &str| oslist.split(',').any(|os| os.trim().eq_ignore_ascii_case(name));
    let platform = match steamos {
        Some("1") => Platform::Unsupported,
        _ if lists("linux") => Platform::Linux,
        _ if oslist.trim().is_empty() => Platform::NoOsListed,
        Some("2" | "3") => Platform::Proton,
        _ => Platform::Unrated,
    };
    GameOs { platform, windows: lists("windows"), macos: lists("macos") }
}

/// Parse appinfo.vdf (format v29) or one appinfo_XX.vdf shard into {appid: (name, lowercase type, OS support)}.
pub fn parse_appinfo(data: &[u8]) -> Result<AppInfo, String> {
    let corrupt = || "Steam's app info cache couldn't be read. Restarting Steam rewrites it.".to_string();
    let mut reader = Reader { data, pos: 0 };
    let apps = match reader.u32().ok_or_else(corrupt)? {
        APPINFO_MAGIC_V29 => parse_appinfo_v29(reader),
        APPINFO_MAGIC_SHARD => parse_appinfo_shard(reader),
        magic => {
            return Err(format!(
                "Steam's app info cache uses a format this app doesn't know yet ({magic:#x}). An update to this app is needed."
            ));
        }
    };
    apps.ok_or_else(corrupt)
}

fn parse_appinfo_v29(mut reader: Reader) -> Option<AppInfo> {
    reader.u32()?;
    let strings_offset = u64::from_le_bytes(reader.take(8)?.try_into().unwrap()) as usize;
    let mut table = Reader { data: reader.data, pos: strings_offset };
    let count = table.u32()? as usize;
    let strings = string_table(reader.data.get(table.pos..)?, count);

    // infostate, last_updated, access_token, sha1, change_number, binary_sha1
    const ENTRY_HEADER_SIZE: usize = 4 + 4 + 8 + 20 + 4 + 20;
    let mut apps = HashMap::new();
    loop {
        let appid = reader.u32()?;
        if appid == 0 {
            return Some(apps);
        }
        let size = reader.u32()? as usize;
        let end = reader.pos.checked_add(size)?;
        reader.take(ENTRY_HEADER_SIZE)?;
        insert_app(&mut apps, appid, &reader.node(&strings, 0)?);
        reader.pos = end;
    }
}

/// A shard is a header, an index, a string table, and then each app as a 20-byte hash
/// followed by its KeyValues. Index entries vary in length, so the index is skipped and
/// the apps are read back to back, taking the appid from each app's own KeyValues.
fn parse_appinfo_shard(mut reader: Reader) -> Option<AppInfo> {
    // version, shard number, shard count, app count
    reader.take(4 * 4)?;
    let index_size = reader.u32()? as usize;
    let string_count = reader.u32()? as usize;
    let strings_size = reader.u32()? as usize;
    let data_size = reader.u32()? as usize;
    reader.take(8)?;
    reader.take(index_size)?;
    let strings = string_table(reader.take(strings_size)?, string_count);

    let mut data = Reader { data: reader.take(data_size)?, pos: 0 };
    let mut apps = HashMap::new();
    while data.pos < data.data.len() {
        data.take(20)?;
        let node = data.node(&strings, 0)?;
        if let Some(appid) = node.get("appinfo").and_then(|a| a.str("appid")).and_then(|id| id.parse().ok()) {
            insert_app(&mut apps, appid, &node);
        }
    }
    Some(apps)
}

fn string_table(bytes: &[u8], count: usize) -> Vec<&[u8]> {
    bytes.split(|&b| b == 0).take(count).collect()
}

fn insert_app(apps: &mut AppInfo, appid: u32, node: &Node) {
    if let Some(common) = node.get_path(&["appinfo", "common"])
        && let Some(name) = common.str("name")
    {
        let kind = common.str("type").unwrap_or_default().to_lowercase();
        let steamos = common.get("steam_deck_compatibility").and_then(|c| c.str("steamos_compatibility"));
        let os = classify_os(common.str("oslist").unwrap_or_default(), steamos);
        apps.insert(appid, (name.to_string(), kind, os));
    }
}

/// Every app Steam has metadata for: from the shards in appcache/appinfo/ if there are any,
/// otherwise from appcache/appinfo.vdf, which older Steam versions write.
fn load_appinfo(steam_dir: &Path) -> Result<AppInfo, String> {
    let is_shard = |path: &PathBuf| {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        name.starts_with("appinfo_") && name.ends_with(".vdf")
    };
    let shards: Vec<PathBuf> = fs::read_dir(steam_dir.join("appcache/appinfo"))
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(is_shard)
        .collect();
    let paths = if shards.is_empty() { vec![steam_dir.join("appcache/appinfo.vdf")] } else { shards };
    let mut apps = AppInfo::new();
    for path in paths {
        let bytes = fs::read(&path).map_err(|e| format!("Couldn't read {}: {e}", path.display()))?;
        apps.extend(parse_appinfo(&bytes)?);
    }
    Ok(apps)
}

fn load_installed(steam_dir: &Path) -> HashSet<u32> {
    let Ok(doc) = load_vdf(&steam_dir.join("config/libraryfolders.vdf")) else {
        return HashSet::new();
    };
    let folders = doc.get("libraryfolders").map(Node::entries).unwrap_or_default();
    folders
        .iter()
        .filter_map(|(_, folder)| folder.get("apps"))
        .flat_map(Node::entries)
        .filter_map(|(appid, _)| appid.parse().ok())
        .collect()
}

/// Appids in the user's Hidden collection, which Steam syncs to this file.
fn load_hidden(user_dir: &Path) -> HashSet<u32> {
    let path = user_dir.join("config/cloudstorage/cloud-storage-namespace-1.json");
    let parse = || -> Option<HashSet<u32>> {
        let entries: serde_json::Value = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
        let entry = entries.as_array()?.iter().find(|e| e[0] == "user-collections.hidden")?;
        let value: serde_json::Value = serde_json::from_str(entry[1]["value"].as_str()?).ok()?;
        Some(value["added"].as_array()?.iter().filter_map(|id| id.as_u64()).map(|id| id as u32).collect())
    };
    parse().unwrap_or_default()
}

/// {appid: (minutes, last_played)} from the account's localconfig.vdf.
fn load_local_stats(user_dir: &Path) -> Result<Stats, String> {
    let doc = load_vdf(&user_dir.join("config/localconfig.vdf"))?;
    let apps = doc
        .get_path(&["UserLocalConfigStore", "Software", "Valve", "Steam", "apps"])
        .map(Node::entries)
        .unwrap_or_default();
    let number = |app: &Node, key| app.str(key).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    Ok(apps
        .iter()
        .filter_map(|(appid, app)| {
            let last_played = Some(number(app, "LastPlayed")).filter(|&t| t >= MIN_REAL_TIMESTAMP).unwrap_or(0);
            Some((appid.parse().ok()?, (number(app, "Playtime"), last_played)))
        })
        .collect())
}

fn parse_owned_games(body: &str) -> Result<Owned, String> {
    let value: serde_json::Value = serde_json::from_str(body).map_err(|_| "unexpected response".to_string())?;
    let games = value["response"]["games"].as_array().map(Vec::as_slice).unwrap_or_default();
    Ok(games
        .iter()
        .filter_map(|game| {
            let appid = game["appid"].as_u64()? as u32;
            let name = game["name"].as_str().unwrap_or_default().to_string();
            let minutes = game["playtime_forever"].as_u64().unwrap_or(0);
            Some((appid, (name, minutes, game["rtime_last_played"].as_u64().unwrap_or(0))))
        })
        .collect())
}

/// The full library from the Web API. Errors never contain the URL, which holds the key.
fn fetch_owned_games(api_key: &str, steamid: u64) -> Result<Owned, String> {
    let mut response = ureq::get(OWNED_GAMES_URL)
        .query("key", api_key)
        .query("steamid", steamid.to_string())
        .query("include_appinfo", "1")
        .query("include_played_free_games", "1")
        .query("skip_unvetted_apps", "0")
        .config()
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .call()
        .map_err(|e| match e {
            ureq::Error::StatusCode(code) => format!("HTTP {code}"),
            _ => "no connection".to_string(),
        })?;
    let body = response.body_mut().read_to_string().map_err(|_| "unexpected response".to_string())?;
    parse_owned_games(&body)
}

/// Combine the sources into games, keeping only visible real games.
///
/// Without `owned`, the library is limited to apps Steam has local play data for,
/// and apps missing from appinfo are dropped since their type is unknown.
fn build_library(appinfo: &AppInfo, stats: &Stats, installed: &HashSet<u32>, hidden: &HashSet<u32>, owned: Option<&Owned>) -> Vec<Game> {
    let appids: HashSet<u32> = match owned {
        Some(owned) => owned.keys().copied().collect(),
        None => stats.keys().copied().collect(),
    };
    appids
        .into_iter()
        .filter(|appid| !hidden.contains(appid))
        .filter_map(|appid| {
            let (mut name, kind, os) = appinfo.get(&appid).cloned().unwrap_or_default();
            if !(kind == "game" || (kind.is_empty() && owned.is_some())) {
                return None;
            }
            let (mut minutes, mut last_played) = stats.get(&appid).copied().unwrap_or((0, 0));
            if let Some((owned_name, owned_minutes, owned_last)) = owned.and_then(|o| o.get(&appid)) {
                if name.is_empty() {
                    name = owned_name.clone();
                }
                minutes = minutes.max(*owned_minutes);
                last_played = last_played.max(*owned_last);
            }
            if name.is_empty() {
                name = format!("App {appid}");
            }
            Some(Game { appid, name, minutes, last_played, installed: installed.contains(&appid), os })
        })
        .collect()
}

pub fn load_library(override_dir: Option<&Path>, api_key: Option<&str>) -> Result<Library, String> {
    let steam_dir = find_steam_dir(override_dir)?;
    let steamid = active_steamid(&steam_dir)?;
    let user_dir = steam_dir.join("userdata").join(steamid.saturating_sub(STEAMID64_BASE).to_string());

    let mut warning = None;
    let owned = api_key.and_then(|key| match fetch_owned_games(key, steamid) {
        Ok(owned) if !owned.is_empty() => Some(owned),
        Ok(_) => {
            warning = Some("Steam returned no games for your API key, so never-played games are missing.".to_string());
            None
        }
        Err(reason) => {
            warning = Some(format!("Steam Web API failed ({reason}), so never-played games are missing."));
            None
        }
    });

    let appinfo = load_appinfo(&steam_dir)?;
    let stats = load_local_stats(&user_dir)?;
    let games = build_library(&appinfo, &stats, &load_installed(&steam_dir), &load_hidden(&user_dir), owned.as_ref());
    Ok(Library { games, steam_dir, warning })
}

#[cfg(test)]
pub mod tests {
    use super::*;

    type TestApp<'a> = (u32, &'a str, &'a str, Option<&'a str>, Option<i32>);

    fn build_appinfo(apps: &[(u32, &str, &str)]) -> Vec<u8> {
        let apps: Vec<_> = apps.iter().map(|&(appid, name, kind)| (appid, name, kind, None, None)).collect();
        build_appinfo_with_platforms(&apps)
    }

    const TEST_STRINGS: [&str; 8] = ["appinfo", "common", "name", "type", "appid", "oslist", "steam_deck_compatibility", "steamos_compatibility"];

    /// One app's binary KeyValues, keyed by indices into TEST_STRINGS.
    fn app_kv(&(appid, name, kind, oslist, steamos): &TestApp) -> Vec<u8> {
        let key = |kind: u8, name: &str| {
            let mut bytes = vec![kind];
            let index = TEST_STRINGS.iter().position(|s| *s == name).unwrap() as i32;
            bytes.extend(index.to_le_bytes());
            bytes
        };
        let mut kv = key(0, "appinfo");
        kv.extend(key(2, "appid"));
        kv.extend((appid as i32).to_le_bytes());
        kv.extend(key(0, "common"));
        kv.extend(key(1, "name"));
        kv.extend(name.as_bytes());
        kv.push(0);
        kv.extend(key(1, "type"));
        kv.extend(kind.as_bytes());
        kv.push(0);
        if let Some(oslist) = oslist {
            kv.extend(key(1, "oslist"));
            kv.extend(oslist.as_bytes());
            kv.push(0);
        }
        if let Some(steamos) = steamos {
            kv.extend(key(0, "steam_deck_compatibility"));
            kv.extend(key(2, "steamos_compatibility"));
            kv.extend(steamos.to_le_bytes());
            kv.push(8);
        }
        kv.extend([8, 8, 8]);
        kv
    }

    fn string_table_bytes() -> Vec<u8> {
        TEST_STRINGS.iter().flat_map(|s| s.bytes().chain([0])).collect()
    }

    fn build_appinfo_with_platforms(apps: &[TestApp]) -> Vec<u8> {
        let mut body = Vec::new();
        for app in apps {
            let mut entry = vec![0u8; 4 + 4 + 8 + 20 + 4 + 20];
            entry.extend(app_kv(app));
            body.extend(app.0.to_le_bytes());
            body.extend((entry.len() as u32).to_le_bytes());
            body.extend(entry);
        }
        body.extend(0u32.to_le_bytes());
        let mut data = APPINFO_MAGIC_V29.to_le_bytes().to_vec();
        data.extend(1u32.to_le_bytes());
        data.extend(((16 + body.len()) as u64).to_le_bytes());
        data.extend(body);
        data.extend((TEST_STRINGS.len() as u32).to_le_bytes());
        data.extend(string_table_bytes());
        data
    }

    /// A shard like Steam's appinfo_XX.vdf. The index entries are filler, since they aren't read.
    fn build_shard(apps: &[(u32, &str, &str)]) -> Vec<u8> {
        let index = vec![0xAAu8; apps.len() * 80 + 2];
        let strings = string_table_bytes();
        let mut body = Vec::new();
        for &(appid, name, kind) in apps {
            body.extend([0x55u8; 20]);
            body.extend(app_kv(&(appid, name, kind, None, None)));
        }
        let mut data = APPINFO_MAGIC_SHARD.to_le_bytes().to_vec();
        for n in [1, 0, 256, apps.len(), index.len(), TEST_STRINGS.len(), strings.len(), body.len()] {
            data.extend((n as u32).to_le_bytes());
        }
        data.extend([0u8; 8]);
        data.extend(index);
        data.extend(strings);
        data.extend(body);
        data
    }

    pub fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sgp-test-{}", fastrand::u64(..)));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: PathBuf, content: impl AsRef<[u8]>) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    const STEAMID: u64 = 76561198000000001;

    fn fake_steam() -> PathBuf {
        let root = temp_dir();
        write(
            root.join("config/loginusers.vdf"),
            format!("\"users\"\n{{\n\"76561198000000000\"\n{{\n\"Timestamp\" \"100\"\n}}\n\"{STEAMID}\"\n{{\n\"Timestamp\" \"200\"\n}}\n}}\n"),
        );
        write(root.join("config/libraryfolders.vdf"), "\"libraryfolders\" { \"0\" { \"path\" \"/x\" \"apps\" { \"1\" \"123\" } } }");
        write(root.join("appcache/appinfo.vdf"), build_appinfo(&[(1, "Alpha", "Game"), (2, "Beta", "game"), (3, "Proton", "Tool"), (7, "Secret", "game")]));
        let user = root.join("userdata").join((STEAMID - STEAMID64_BASE).to_string());
        write(
            user.join("config/localconfig.vdf"),
            "\"UserLocalConfigStore\" { \"Software\" { \"valve\" { \"Steam\" { \"apps\" {
                \"1\" { \"Playtime\" \"600\" \"LastPlayed\" \"1500000000\" }
                \"2\" { \"Playtime\" \"60\" \"LastPlayed\" \"86400\" }
                \"3\" { \"Playtime\" \"5\" \"LastPlayed\" \"1500000000\" }
                \"7\" { \"Playtime\" \"5\" \"LastPlayed\" \"1500000000\" }
                \"99\" { \"Playtime\" \"5\" }
            } } } } }",
        );
        write(
            user.join("config/cloudstorage/cloud-storage-namespace-1.json"),
            r#"[["user-collections.uc-1",{"is_deleted":true}],["user-collections.hidden",{"value":"{\"added\":[7]}"}]]"#,
        );
        root
    }

    #[test]
    fn appinfo_reads_names_and_lowercases_types() {
        let apps = parse_appinfo(&build_appinfo(&[(10, "CS", "Game"), (20, "Proton", "Tool")])).unwrap();
        assert_eq!(apps[&10], ("CS".to_string(), "game".to_string(), GameOs::default()));
        assert_eq!(apps[&20].1, "tool");
    }

    #[test]
    fn appinfo_reads_each_platform() {
        let apps = parse_appinfo(&build_appinfo_with_platforms(&[
            (1, "Native", "game", Some("windows,macos,linux"), Some(3)),
            (2, "Windows rated", "game", Some("windows"), Some(2)),
            (3, "Windows unrated", "game", Some("windows"), None),
            (4, "Anti-cheat", "game", Some("windows"), Some(1)),
            (5, "Listed yet unsupported", "game", Some("windows,linux"), Some(1)),
            (6, "No OS", "game", None, Some(2)),
            (7, "No OS unsupported", "game", None, Some(1)),
        ]))
        .unwrap();
        let platform = |appid| apps[&appid].2.platform;
        assert_eq!(platform(1), Platform::Linux);
        assert_eq!(platform(2), Platform::Proton);
        assert_eq!(platform(3), Platform::Unrated);
        assert_eq!(platform(4), Platform::Unsupported);
        assert_eq!(platform(5), Platform::Unsupported);
        assert_eq!(platform(6), Platform::NoOsListed);
        assert_eq!(platform(7), Platform::Unsupported);
        assert!(apps[&1].2.windows && apps[&1].2.macos);
        assert!(apps[&4].2.windows && !apps[&4].2.macos, "unsupported on Linux still runs on Windows");
        assert!(!apps[&6].2.windows && !apps[&6].2.macos);
    }

    #[test]
    fn platform_reads_the_os_list_loosely() {
        assert_eq!(classify_os("macos, Linux", None).platform, Platform::Linux);
        assert!(classify_os("macos, Linux", None).macos);
        assert_eq!(classify_os("windows", Some("0")).platform, Platform::Unrated);
        assert_eq!(classify_os("", None).platform, Platform::NoOsListed);
        assert_eq!(classify_os("linuxish", Some("3")).platform, Platform::Proton);
    }

    #[test]
    fn appinfo_unknown_format_and_truncation_are_errors() {
        let mut old = build_appinfo(&[]);
        old[0] = 0x28;
        assert!(parse_appinfo(&old).unwrap_err().contains("format"));
        let data = build_appinfo(&[(10, "A", "game")]);
        for len in [0, 3, 12, 40, 70] {
            assert!(parse_appinfo(&data[..len]).is_err(), "len {len}");
        }
    }

    #[test]
    fn appinfo_reads_shards() {
        let apps = parse_appinfo(&build_shard(&[(10, "CS", "Game"), (20, "Proton", "Tool")])).unwrap();
        assert_eq!(apps[&10], ("CS".to_string(), "game".to_string(), GameOs::default()));
        assert_eq!(apps[&20].1, "tool");
        assert!(parse_appinfo(&build_shard(&[])).unwrap().is_empty());
    }

    #[test]
    fn truncated_shard_is_an_error() {
        let data = build_shard(&[(10, "A", "game")]);
        for len in [3, 20, 44, 100, data.len() - 1] {
            assert!(parse_appinfo(&data[..len]).is_err(), "len {len}");
        }
    }

    #[test]
    fn library_reads_shards_over_old_appinfo() {
        let root = fake_steam();
        write(root.join("appcache/appinfo/appinfo_00.vdf"), build_shard(&[(1, "Alpha (shard)", "game")]));
        write(root.join("appcache/appinfo/appinfo_01.vdf"), build_shard(&[(2, "Beta (shard)", "game")]));
        write(root.join("appcache/appinfo/notes.txt"), "not a shard");
        let mut games = load_library(Some(&root), None).unwrap().games;
        games.sort_by_key(|g| g.appid);
        assert_eq!(games.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(), ["Alpha (shard)", "Beta (shard)"]);
    }

    #[test]
    fn newest_account_wins_without_flag_and_flag_wins_over_timestamp() {
        let root = fake_steam();
        assert_eq!(active_steamid(&root).unwrap(), STEAMID);
        write(root.join("config/loginusers.vdf"), "\"users\" { \"111\" { \"MostRecent\" \"1\" \"Timestamp\" \"1\" } \"222\" { \"Timestamp\" \"9\" } }");
        assert_eq!(active_steamid(&root).unwrap(), 111);
    }

    #[test]
    fn local_library_drops_tools_hidden_and_unknown_apps() {
        let root = fake_steam();
        let library = load_library(Some(&root), None).unwrap();
        let mut games = library.games;
        games.sort_by_key(|g| g.appid);
        assert_eq!(games.iter().map(|g| g.appid).collect::<Vec<_>>(), [1, 2]);
        assert!(games[0].installed);
        assert_eq!(games[0].minutes, 600);
        assert!(!games[1].installed);
        assert_eq!(games[1].last_played, 0, "placeholder timestamp counts as never");
    }

    #[test]
    fn owned_games_add_unplayed_drop_unowned_and_merge_stats() {
        let linux = GameOs { platform: Platform::Linux, ..GameOs::default() };
        let appinfo = AppInfo::from([(1, ("Game".into(), "game".into(), linux)), (3, ("Demo".into(), "demo".into(), linux))]);
        let stats = Stats::from([(1, (60, 100)), (5, (5, 100))]);
        let owned = Owned::from([(1, ("Game".into(), 30, 200)), (7, ("Backlog".into(), 0, 0)), (3, ("Demo".into(), 0, 0))]);
        let mut games = build_library(&appinfo, &stats, &HashSet::new(), &HashSet::new(), Some(&owned));
        games.sort_by_key(|g| g.appid);
        assert_eq!(games.iter().map(|g| g.appid).collect::<Vec<_>>(), [1, 7]);
        assert_eq!((games[0].minutes, games[0].last_played), (60, 200));
        assert_eq!(games[1].name, "Backlog");
        assert_eq!(games[0].os.platform, Platform::Linux);
        assert_eq!(games[1].os, GameOs::default(), "not in appinfo, so nothing is known");
    }

    #[test]
    fn owned_games_response_parses() {
        let owned = parse_owned_games(r#"{"response":{"games":[{"appid":1,"name":"A","playtime_forever":5,"rtime_last_played":9},{"appid":2}]}}"#).unwrap();
        assert_eq!(owned[&1], ("A".to_string(), 5, 9));
        assert_eq!(owned[&2], (String::new(), 0, 0));
        assert!(parse_owned_games(r#"{"response":{}}"#).unwrap().is_empty());
        assert!(parse_owned_games("<html>").is_err());
    }

    #[test]
    fn missing_steam_is_a_helpful_error() {
        let err = load_library(Some(Path::new("/nonexistent")), None).err().unwrap();
        assert!(err.contains("--steam-dir"));
    }
}
