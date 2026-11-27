import io
import json
import random
import struct
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

import vdf

import steam_game_picker as sgp

NOW = 1_800_000_000
DAY = sgp.SECONDS_PER_DAY


def build_appinfo(apps):
    """Build a v29 appinfo.vdf from {appid: (name, type)}."""
    strings = ["appinfo", "common", "name", "type", "appid"]
    index = {s: i for i, s in enumerate(strings)}

    def key(kind, name):
        return bytes([kind]) + struct.pack("<i", index[name])

    body = b""
    for appid, (name, kind) in apps.items():
        node = key(0, "appinfo") + key(2, "appid") + struct.pack("<i", appid) + key(0, "common")
        node += key(1, "name") + name.encode() + b"\0"
        node += key(1, "type") + kind.encode() + b"\0"
        node += b"\x08\x08\x08"
        entry = b"\0" * (4 + 4 + 8 + 20 + 4 + 20) + node
        body += struct.pack("<II", appid, len(entry)) + entry
    body += struct.pack("<I", 0)
    table = struct.pack("<I", len(strings)) + b"".join(s.encode() + b"\0" for s in strings)
    return struct.pack("<IIq", sgp.APPINFO_MAGIC_V29, 1, 16 + len(body)) + body + table


class ParseAppinfoTest(unittest.TestCase):
    def test_reads_name_and_lowercased_type(self):
        data = build_appinfo({10: ("Counter-Strike", "Game"), 20: ("Proton", "Tool")})
        self.assertEqual(
            sgp.parse_appinfo(data), {10: ("Counter-Strike", "game"), 20: ("Proton", "tool")}
        )

    def test_unknown_format_is_a_clear_error(self):
        with self.assertRaisesRegex(sgp.PickerError, "Unsupported"):
            sgp.parse_appinfo(struct.pack("<IIq", 0x07564428, 1, 16))

    def test_truncated_file_is_a_clear_error(self):
        with self.assertRaisesRegex(sgp.PickerError, "Could not read"):
            sgp.parse_appinfo(build_appinfo({10: ("A", "game")})[:40])


class BuildLibraryTest(unittest.TestCase):
    appinfo = {
        1: ("Game", "game"),
        2: ("Tool", "tool"),
        3: ("Demo", "demo"),
        4: ("Hidden", "game"),
    }

    def test_local_only_keeps_visible_real_games(self):
        stats = {1: (60, NOW), 2: (5, NOW), 3: (5, NOW), 4: (5, NOW), 99: (5, NOW)}
        games = sgp.build_library(self.appinfo, stats, {1}, {4})
        self.assertEqual([(g.appid, g.installed) for g in games], [(1, True)])

    def test_owned_adds_unplayed_games_and_drops_unowned(self):
        stats = {1: (60, 100), 5: (5, 100)}
        owned = {1: ("Game", 30, 200), 7: ("Backlog", 0, 0), 3: ("Demo", 0, 0)}
        games = {g.appid: g for g in sgp.build_library(self.appinfo, stats, set(), set(), owned)}
        self.assertEqual(sorted(games), [1, 7])
        self.assertEqual((games[1].minutes, games[1].last_played), (60, 200))
        self.assertEqual(games[7].name, "Backlog")


class RankingTest(unittest.TestCase):
    def game(self, appid, minutes=0, days_ago=None):
        last_played = 0 if days_ago is None else NOW - int(days_ago * DAY)
        return sgp.Game(appid, f"G{appid}", minutes, last_played)

    def order(self, games, playtime_weight, recency_weight):
        return [g.appid for _, g in sgp.rank(games, playtime_weight, recency_weight, NOW)]

    def test_exclude_recent_boundary(self):
        games = [self.game(1, days_ago=2.9), self.game(2, days_ago=3.1), self.game(3)]
        self.assertEqual([g.appid for g in sgp.exclude_recent(games, 3, NOW)], [2, 3])

    def test_weights_decide_between_playtime_and_recency(self):
        games = [self.game(1, 6000, 1000), self.game(2, 10, 5)]
        self.assertEqual(self.order(games, 1, 0), [1, 2])
        self.assertEqual(self.order(games, 0, 1), [2, 1])

    def test_negative_weights_flip_the_preference(self):
        games = [self.game(1, 6000, 5), self.game(2, 10, 1000), self.game(3, 0)]
        self.assertEqual(self.order(games, 0, -1)[0], 3)
        self.assertEqual(self.order(games, -1, 0)[0], 3)
        self.assertEqual(self.order(games[:2], 0, -1), [2, 1])

    def test_scores_stay_between_zero_and_one(self):
        games = [self.game(1, 6000, 0), self.game(2)]
        for weights in ((5, 5), (-5, 5), (5, -5), (-5, -5)):
            for score, _ in sgp.rank(games, *weights, NOW):
                self.assertTrue(0 <= score <= 1)

    def test_zero_weights_rejected(self):
        with self.assertRaises(sgp.PickerError):
            sgp.rank([self.game(1)], 0, 0, NOW)

    def test_all_zero_playtime_does_not_crash(self):
        self.assertEqual(len(sgp.rank([self.game(1), self.game(2)], 1, 0, NOW)), 2)

    def test_pick_favours_higher_scores_within_top(self):
        ranked = [(1.0, "best"), (0.5, "mid"), (0.1, "outside")]
        rng = random.Random(1)
        picks = [sgp.pick(ranked, 2, rng)[1] for _ in range(2000)]
        self.assertNotIn("outside", picks)
        self.assertGreater(picks.count("best"), picks.count("mid") * 2)

    def test_pick_handles_all_zero_scores(self):
        self.assertEqual(sgp.pick([(0.0, "a")], 5)[1], "a")


class SteamDirTest(unittest.TestCase):
    """Runs against a fake Steam directory, covering the file formats end to end."""

    STEAMID = 76561198000000001
    ACCOUNT = STEAMID - sgp.STEAMID64_BASE

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.user = self.root / "userdata" / str(self.ACCOUNT)
        (self.root / "config").mkdir()
        (self.root / "appcache").mkdir()
        (self.user / "config" / "cloudstorage").mkdir(parents=True)
        users = {
            "76561198000000000": {"AccountName": "old", "Timestamp": "100"},
            str(self.STEAMID): {"AccountName": "new", "Timestamp": "200"},
        }
        (self.root / "config" / "loginusers.vdf").write_text(vdf.dumps({"users": users}))
        (self.root / "config" / "libraryfolders.vdf").write_text(
            vdf.dumps({"libraryfolders": {"0": {"path": "/x", "apps": {"1": "123"}}}})
        )
        (self.root / "appcache" / "appinfo.vdf").write_bytes(
            build_appinfo({1: ("Alpha", "game"), 2: ("Beta", "game"), 3: ("Recent", "game")})
        )
        apps = {
            "1": {"Playtime": "600", "LastPlayed": "1500000000"},
            "2": {"Playtime": "60", "LastPlayed": "86400"},
            "3": {"Playtime": "60", "LastPlayed": str(int(time.time()))},
            "4": {"cloud": {}},
        }
        store = {"Software": {"valve": {"Steam": {"apps": apps}}}}
        (self.user / "config" / "localconfig.vdf").write_text(
            vdf.dumps({"UserLocalConfigStore": store})
        )
        namespace = self.user / "config" / "cloudstorage" / "cloud-storage-namespace-1.json"
        namespace.write_text(
            json.dumps(
                [
                    ["user-collections.uc-1", {"key": "x", "is_deleted": True}],
                    ["user-collections.hidden", {"value": json.dumps({"added": [7]})}],
                ]
            )
        )

    def run_main(self, *args):
        with mock.patch("builtins.print") as printed:
            code = sgp.main(["--steam-dir", str(self.root), *args])
        return code, "\n".join(" ".join(map(str, c.args)) for c in printed.call_args_list)

    def test_picks_newest_account_without_mostrecent_flag(self):
        self.assertEqual(sgp.active_steamid(self.root), self.STEAMID)

    def test_mostrecent_flag_wins(self):
        users = {"111": {"MostRecent": "1", "Timestamp": "1"}, "222": {"Timestamp": "9"}}
        (self.root / "config" / "loginusers.vdf").write_text(vdf.dumps({"users": users}))
        self.assertEqual(sgp.active_steamid(self.root), 111)

    def test_placeholder_timestamp_counts_as_never(self):
        stats = sgp.load_local_stats(self.user)
        self.assertEqual(stats[2], (60, 0))
        self.assertEqual(stats[4], (0, 0))

    def test_hidden_collection_read(self):
        self.assertEqual(sgp.load_hidden(self.user), {7})

    def test_missing_hidden_file_is_empty(self):
        self.assertEqual(sgp.load_hidden(self.root), set())

    def test_list_excludes_recent_game_and_ranks_rest(self):
        code, out = self.run_main("--list")
        self.assertEqual(code, 0)
        self.assertIn("2 of 3 games", out)
        self.assertNotIn("Recent", out)
        self.assertLess(out.index("Alpha"), out.index("Beta"))

    def test_installed_filter(self):
        _, out = self.run_main("--list", "--installed")
        self.assertIn("Alpha", out)
        self.assertNotIn("Beta", out)

    def test_nothing_left_returns_error(self):
        with mock.patch("sys.stderr"):
            self.assertEqual(self.run_main("--days", "99999")[0], 1)

    def test_api_failure_falls_back_to_local_and_hides_key(self):
        with (
            mock.patch.dict("os.environ", {"STEAM_API_KEY": "SECRETKEY"}),
            mock.patch.object(sgp, "fetch_owned_games", side_effect=OSError("SECRETKEY in url")),
            mock.patch("sys.stderr") as stderr,
        ):
            code, out = self.run_main("--list")
        self.assertEqual(code, 0)
        self.assertIn("Alpha", out)
        self.assertNotIn("SECRETKEY", "".join(str(c) for c in stderr.mock_calls))

    def test_api_library_adds_unplayed_game(self):
        owned = {1: ("Alpha", 600, 0), 9: ("Backlog", 0, 0)}
        with (
            mock.patch.dict("os.environ", {"STEAM_API_KEY": "k"}),
            mock.patch.object(sgp, "fetch_owned_games", return_value=owned),
        ):
            _, out = self.run_main("--list")
        self.assertIn("Backlog", out)
        self.assertNotIn("Beta", out)

    def test_fetch_owned_games_parses_response(self):
        body = {
            "response": {
                "games": [
                    {"appid": 1, "name": "A", "playtime_forever": 5, "rtime_last_played": 9},
                    {"appid": 2},
                ]
            }
        }
        response = mock.MagicMock()
        response.__enter__.return_value = io.BytesIO(json.dumps(body).encode())
        with mock.patch("urllib.request.urlopen", return_value=response) as urlopen:
            games = sgp.fetch_owned_games("KEY", 123)
        self.assertEqual(games, {1: ("A", 5, 9), 2: ("", 0, 0)})
        self.assertIn("steamid=123", urlopen.call_args.args[0])


class OpenInSteamTest(unittest.TestCase):
    def test_passes_url_to_opener(self):
        with (
            mock.patch("shutil.which", return_value="/usr/bin/xdg-open"),
            mock.patch("subprocess.run", return_value=mock.Mock(returncode=0)) as run,
        ):
            sgp.open_in_steam("steam://rungameid/10")
        run.assert_called_once_with(["/usr/bin/xdg-open", "steam://rungameid/10"], check=False)

    def test_failure_is_reported(self):
        with (
            mock.patch("shutil.which", return_value="/usr/bin/xdg-open"),
            mock.patch("subprocess.run", return_value=mock.Mock(returncode=4)),
            self.assertRaises(sgp.PickerError),
        ):
            sgp.open_in_steam("steam://rungameid/10")


if __name__ == "__main__":
    unittest.main()
