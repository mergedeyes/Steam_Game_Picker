#!/usr/bin/env python3
"""Pick a game from your Steam library, ranked by playtime and last played."""

import argparse
import json
import math
import os
import random
import shutil
import struct
import subprocess
import sys
import time
import urllib.parse
import urllib.request
from dataclasses import dataclass
from pathlib import Path

import vdf

STEAM_DIRS = [
    "~/.local/share/Steam",
    "~/.steam/steam",
    "~/.var/app/com.valvesoftware.Steam/.local/share/Steam",
]
STEAMID64_BASE = 76561197960265728
APPINFO_MAGIC_V29 = 0x07564429
OWNED_GAMES_URL = "https://api.steampowered.com/IPlayerService/GetOwnedGames/v1/"
SECONDS_PER_DAY = 86400
# Steam writes small placeholder timestamps (e.g. 86400) for apps it never tracked.
MIN_REAL_TIMESTAMP = 10 * SECONDS_PER_DAY
# A game's recency score halves for every this many days it stays unplayed.
RECENCY_HALF_LIFE_DAYS = 90
# Squaring the scores makes higher-ranked games noticeably more likely to be picked.
PICK_SHARPNESS = 2


class PickerError(Exception):
    """A problem worth showing to the user without a traceback."""


@dataclass
class Game:
    appid: int
    name: str
    minutes: int = 0
    last_played: int = 0
    installed: bool = False


def find_steam_dir(override=None):
    candidates = [override] if override else STEAM_DIRS
    for candidate in candidates:
        path = Path(candidate).expanduser()
        if (path / "config" / "loginusers.vdf").is_file():
            return path.resolve()
    raise PickerError(f"No Steam installation found in: {', '.join(candidates)}")


def load_vdf(path):
    with open(path, encoding="utf-8", errors="replace") as f:
        return vdf.load(f)


def get_ci(mapping, key, default=None):
    """Steam's casing of VDF keys varies between installs ("Valve" vs "valve")."""
    for candidate, value in mapping.items():
        if candidate.lower() == key.lower():
            return value
    return default


def active_steamid(steam_dir):
    """Return the SteamID64 of the most recently logged in account."""
    users = get_ci(load_vdf(steam_dir / "config" / "loginusers.vdf"), "users", {})
    if not users:
        raise PickerError("No Steam accounts found in loginusers.vdf")
    for steamid, info in users.items():
        if get_ci(info, "MostRecent") == "1":
            return int(steamid)
    return int(max(users, key=lambda s: int(get_ci(users[s], "Timestamp", "0"))))


def parse_appinfo(data):
    """Parse appinfo.vdf (format v29) into {appid: (name, lowercase type)}."""
    try:
        magic, _universe, strings_offset = struct.unpack_from("<IIq", data, 0)
        if magic != APPINFO_MAGIC_V29:
            raise PickerError(f"Unsupported appinfo.vdf format {magic:#x}; Steam may have changed it")
        count = struct.unpack_from("<I", data, strings_offset)[0]
    except struct.error as e:
        raise PickerError(f"Could not read appinfo.vdf: {e}") from e

    strings = data[strings_offset + 4 :].split(b"\0", count)[:count]
    fixed_size = {2: "<i", 3: "<f", 4: "<i", 6: "<i", 7: "<Q", 10: "<q"}

    def parse_node(pos):
        node = {}
        while True:
            kind = data[pos]
            pos += 1
            if kind == 8:
                return node, pos
            key_index = struct.unpack_from("<i", data, pos)[0]
            pos += 4
            key = strings[key_index].decode("utf-8", "replace")
            if kind == 0:
                node[key], pos = parse_node(pos)
            elif kind == 1:
                end = data.index(b"\0", pos)
                node[key] = data[pos:end].decode("utf-8", "replace")
                pos = end + 1
            elif kind in fixed_size:
                node[key] = struct.unpack_from(fixed_size[kind], data, pos)[0]
                pos += struct.calcsize(fixed_size[kind])
            else:
                raise ValueError(f"unknown value type {kind}")

    # infostate, last_updated, access_token, sha1, change_number, binary_sha1
    entry_header_size = 4 + 4 + 8 + 20 + 4 + 20
    apps = {}
    pos = 16
    try:
        while True:
            appid = struct.unpack_from("<I", data, pos)[0]
            if appid == 0:
                return apps
            size = struct.unpack_from("<I", data, pos + 4)[0]
            pos += 8
            node, _ = parse_node(pos + entry_header_size)
            common = node.get("appinfo", {}).get("common", {})
            if "name" in common:
                apps[appid] = (str(common["name"]), str(common.get("type", "")).lower())
            pos += size
    except (struct.error, IndexError, ValueError) as e:
        raise PickerError(f"Could not read appinfo.vdf: {e}") from e


def load_installed(steam_dir):
    path = steam_dir / "config" / "libraryfolders.vdf"
    if not path.is_file():
        return set()
    folders = get_ci(load_vdf(path), "libraryfolders", {})
    return {
        int(appid)
        for folder in folders.values()
        if isinstance(folder, dict)
        for appid in get_ci(folder, "apps", {})
    }


def load_hidden(user_dir):
    """Return appids in the user's Hidden collection, which Steam syncs to this file."""
    path = user_dir / "config" / "cloudstorage" / "cloud-storage-namespace-1.json"
    try:
        for key, entry in json.loads(path.read_text(encoding="utf-8")):
            if key == "user-collections.hidden":
                return set(json.loads(entry["value"]).get("added", []))
    except (OSError, ValueError, KeyError, TypeError, AttributeError):
        pass
    return set()


def load_local_stats(user_dir):
    """Return {appid: (minutes, last_played)} from the account's localconfig.vdf."""
    path = user_dir / "config" / "localconfig.vdf"
    if not path.is_file():
        raise PickerError(f"No play data found at {path}")
    node = load_vdf(path)
    for key in ("UserLocalConfigStore", "Software", "Valve", "Steam", "apps"):
        node = get_ci(node, key, {})
    stats = {}
    for appid, app in node.items():
        if appid.isdigit() and isinstance(app, dict):
            last_played = int(get_ci(app, "LastPlayed", "0"))
            if last_played < MIN_REAL_TIMESTAMP:
                last_played = 0
            stats[int(appid)] = (int(get_ci(app, "Playtime", "0")), last_played)
    return stats


def fetch_owned_games(api_key, steamid):
    """Return {appid: (name, minutes, last_played)} for the full library from the Web API."""
    params = urllib.parse.urlencode(
        {
            "key": api_key,
            "steamid": steamid,
            "include_appinfo": 1,
            "include_played_free_games": 1,
            "skip_unvetted_apps": 0,
        }
    )
    with urllib.request.urlopen(f"{OWNED_GAMES_URL}?{params}", timeout=15) as response:
        payload = json.load(response)
    return {
        game["appid"]: (
            game.get("name", ""),
            game.get("playtime_forever", 0),
            game.get("rtime_last_played", 0),
        )
        for game in payload.get("response", {}).get("games", [])
    }


def build_library(appinfo, stats, installed, hidden, owned=None):
    """Combine the data sources into Game objects, keeping only visible real games.

    Without `owned`, the library is limited to apps Steam has local play data for,
    and apps missing from appinfo are dropped since their type is unknown.
    """
    games = []
    for appid in set(stats) | set(owned or {}):
        if owned is not None and appid not in owned:
            continue
        if appid in hidden:
            continue
        name, kind = appinfo.get(appid, ("", ""))
        if owned is None and kind != "game":
            continue
        if kind not in ("game", ""):
            continue
        minutes, last_played = stats.get(appid, (0, 0))
        if owned is not None:
            owned_name, owned_minutes, owned_last = owned[appid]
            name = name or owned_name
            minutes = max(minutes, owned_minutes)
            last_played = max(last_played, owned_last)
        games.append(Game(appid, name or f"App {appid}", minutes, last_played, appid in installed))
    return games


def exclude_recent(games, days, now):
    cutoff = now - days * SECONDS_PER_DAY
    return [g for g in games if g.last_played < cutoff]


def directed(value, weight):
    """Weight a 0..1 value; a negative weight means "prefer the opposite end"."""
    return abs(weight) * (1 - value if weight < 0 else value)


def rank(games, playtime_weight, recency_weight, now):
    """Return [(score, game)] sorted best first, with scores in 0..1."""
    total_weight = abs(playtime_weight) + abs(recency_weight)
    if total_weight == 0:
        raise PickerError("At least one weight must be non-zero")
    # Log scale, so one 3000 hour game doesn't flatten everything else to zero.
    max_log = math.log1p(max((g.minutes for g in games), default=0)) or 1

    def score(game):
        playtime = math.log1p(game.minutes) / max_log
        recency = 0.0
        if game.last_played:
            days_ago = max(0, now - game.last_played) / SECONDS_PER_DAY
            recency = 0.5 ** (days_ago / RECENCY_HALF_LIFE_DAYS)
        combined = directed(playtime, playtime_weight) + directed(recency, recency_weight)
        return combined / total_weight

    return sorted(((score(g), g) for g in games), key=lambda r: (-r[0], r[1].name.lower()))


def pick(ranked, top, rng=random):
    """Randomly pick from the `top` ranked games, favouring the higher scores."""
    pool = ranked[:top]
    weights = [score**PICK_SHARPNESS + 1e-9 for score, _ in pool]
    return rng.choices(pool, weights=weights)[0]


def format_last_played(game, now):
    if not game.last_played:
        return "never"
    days = int((now - game.last_played) / SECONDS_PER_DAY)
    if days < 60:
        return f"{days} days ago"
    if days < 730:
        return f"{days // 30} months ago"
    return f"{days // 365} years ago"


def describe(game, now):
    where = "installed" if game.installed else "not installed"
    return f"{game.minutes / 60:.1f}h played, last played {format_last_played(game, now)}, {where}"


def print_ranking(ranked, limit, now):
    for position, (score, game) in enumerate(ranked[:limit], 1):
        print(f"{position:4}. {score:.2f}  {game.name}  ({describe(game, now)})")


def open_in_steam(url):
    opener = shutil.which("xdg-open") or shutil.which("steam")
    if not opener:
        raise PickerError(f"Neither xdg-open nor steam found; open {url} manually")
    if subprocess.run([opener, url], check=False).returncode != 0:
        raise PickerError(f"Could not open {url}")


def interactive_loop(ranked, top, now):
    remaining = list(ranked)
    while remaining:
        choice = pick(remaining, top)
        _, game = choice
        print(f"\n> {game.name}\n  {describe(game, now)}")
        if not sys.stdin.isatty():
            return
        verb = "Play" if game.installed else "Install"
        try:
            answer = input(f"  [p] {verb}  [l] Library page  [r] Reroll  [q] Quit: ").strip().lower()
        except (EOFError, KeyboardInterrupt):
            print()
            return
        if answer == "p":
            # Steam shows its install dialog for this URL if the game isn't installed.
            open_in_steam(f"steam://rungameid/{game.appid}")
            return
        if answer == "l":
            open_in_steam(f"steam://nav/games/details/{game.appid}")
            return
        if answer == "q":
            return
        remaining.remove(choice)
    print("No games left to pick from.")


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--playtime-weight", type=float, default=0.6, metavar="W",
                        help="weight of total playtime; negative prefers barely played games (default: 0.6)")
    parser.add_argument("--recency-weight", type=float, default=0.4, metavar="W",
                        help="weight of playing recently; negative prefers long untouched games (default: 0.4)")
    parser.add_argument("--days", type=float, default=3, metavar="N",
                        help="exclude games played in the last N days (default: 3)")
    parser.add_argument("--top", type=int, default=20, metavar="N",
                        help="pick only from the N best ranked games; 1 always takes the best (default: 20)")
    parser.add_argument("--installed", action="store_true", help="only consider installed games")
    parser.add_argument("--list", action="store_true", help="print the top N ranking instead of picking")
    parser.add_argument("--steam-dir", metavar="PATH", help="Steam directory, if not auto-detected")
    args = parser.parse_args(argv)
    if args.top < 1:
        parser.error("--top must be at least 1")
    return args


def main(argv=None):
    args = parse_args(argv)
    now = int(time.time())
    try:
        steam_dir = find_steam_dir(args.steam_dir)
        steamid = active_steamid(steam_dir)
        user_dir = steam_dir / "userdata" / str(steamid - STEAMID64_BASE)

        owned = None
        api_key = os.environ.get("STEAM_API_KEY")
        if api_key:
            try:
                owned = fetch_owned_games(api_key, steamid) or None
                if owned is None:
                    print("Steam Web API returned no games; using local data only.", file=sys.stderr)
            except (OSError, ValueError, KeyError) as e:
                # Only the exception type is shown: the request URL contains the API key.
                print(f"Steam Web API failed ({type(e).__name__}); using local data only.", file=sys.stderr)

        appinfo = parse_appinfo((steam_dir / "appcache" / "appinfo.vdf").read_bytes())
        games = build_library(
            appinfo, load_local_stats(user_dir), load_installed(steam_dir), load_hidden(user_dir), owned
        )
        candidates = exclude_recent(games, args.days, now)
        if args.installed:
            candidates = [g for g in candidates if g.installed]
        if not candidates:
            raise PickerError("No games left after applying the filters")

        ranked = rank(candidates, args.playtime_weight, args.recency_weight, now)
        print(f"{len(candidates)} of {len(games)} games in the running.")
        if args.list:
            print_ranking(ranked, args.top, now)
        else:
            interactive_loop(ranked, args.top, now)
    except (PickerError, OSError) as e:
        print(f"Error: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
