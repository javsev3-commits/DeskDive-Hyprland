"""Run with: python3 -B ~/.local/share/wayland-control/test_server.py"""
import os, sys, tempfile, unittest
from types import SimpleNamespace
from unittest import mock
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import server as s


def win(address, at, size, ws=1, **kw):
    return {"address": address, "class": address, "title": address, "at": at, "size": size, "workspace": {"id": ws, "name": str(ws)},
            "floating": False, "pinned": False, "fullscreen": 0, **kw}


MONS = [{"activeWorkspace": {"id": 1}, "specialWorkspace": {"name": ""}}]


class Chords(unittest.TestCase):
    def test_names_and_symbols(self):
        for chord, want in [(["enter"], ["-k", "Return"]), (["Esc"], ["-k", "Escape"]), (["pagedown"], ["-k", "Next"]),
                            (["?"], ["-k", "U003F"]), (["a"], ["-k", "U0061"]), (["F13"], ["-k", "F13"]),
                            (["A"], ["-k", "U0041"]),
                            (["control", "A"], ["-M", "ctrl", "-k", "U0061", "-m", "ctrl"]),
                            (["win"], ["-M", "logo", "-m", "logo"])]:
            self.assertEqual(s.chord_command(chord), ["wtype"] + want, chord)
        for chord in ([], [""], ["hyper", "a"], ["a", "b"]):
            with self.assertRaises(s.Refused):
                s.chord_command(chord)

    def test_an_alias_cannot_skip_the_confirmation(self):
        with mock.patch.object(s, "guard"), mock.patch.object(s, "must") as must, \
             mock.patch.object(s, "confirm", side_effect=s.Refused("DENIED")) as confirm:
            for chord in (["control", "w"], ["meta", "q"], ["shift", "del"], ["Win", "W"], ["cmd", "Q"], ["alt", "F4"]):
                with self.assertRaises(s.Refused):
                    s.press_key({"chord": chord})
            self.assertEqual(confirm.call_count, 6)
            must.assert_not_called()


class Covering(unittest.TestCase):
    def over(self, target, *others, mons=MONS):
        with mock.patch.object(s, "clients", return_value=[target, *others]), mock.patch.object(s, "hypr", return_value=mons):
            hit = s.covering(target, 50, 50)
            return hit and hit["address"]

    def test_what_takes_the_click(self):
        tiled, box = win("t", [0, 0], [100, 100]), ([0, 0], [100, 100])
        self.assertEqual(self.over(tiled, win("f", *box, floating=True)), "f")
        self.assertIsNone(self.over(tiled, win("f", [60, 60], [10, 10], floating=True)))
        self.assertIsNone(self.over(tiled, win("f", *box, ws=2, floating=True)))
        self.assertIsNone(self.over(win("a", *box, floating=True), win("b", *box, floating=True)))
        self.assertEqual(self.over(win("a", *box, floating=True), win("b", *box, floating=True, pinned=True)), "b")
        self.assertEqual(self.over(tiled, win("full", *box, fullscreen=2)), "full")
        special = [{"activeWorkspace": {"id": 1}, "specialWorkspace": {"id": -98}}]
        self.assertEqual(self.over(tiled, win("s", *box, ws=-98), mons=special), "s")


class Dialogs(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        for p in (mock.patch.object(s, "STOP_FILE", self.dir.name + "/stop"), mock.patch.object(s, "log"),
                  mock.patch.object(s, "expected_pos", (0, 0)), mock.patch.object(s.time, "sleep")):
            p.start()
            self.addCleanup(p.stop)

    def test_no_action_while_any_confirmation_is_open(self):
        for title in s.CONFIRM_TITLES:
            with mock.patch.object(s, "cursor", return_value=(0, 0)), mock.patch.object(s, "clients", return_value=[{"title": title}]):
                with self.assertRaisesRegex(s.Refused, "only the user"):
                    s.guard()

    def test_no_action_while_a_dialog_is_still_starting(self):
        proc = self.dir.name + "/cmdline"
        with mock.patch.object(s, "cursor", return_value=(0, 0)), mock.patch.object(s, "clients", return_value=[]), \
             mock.patch.object(s.glob, "glob", return_value=[proc, self.dir.name + "/gone"]):
            open(proc, "w").write("zenity\0--title=Other\0")
            s.guard()
            open(proc, "w").write("zenity\0--title=DeskDive: confirm action\0")
            with self.assertRaisesRegex(s.Refused, "only the user"):
                s.guard()

    def test_a_jump_is_followed_by_motion_so_the_next_scroll_arrives(self):
        for px, step in ((0, "1"), (960, "-1"), (1919, "-1"), (1920, "1")):
            with mock.patch.object(s, "dispatch"), mock.patch.object(s, "cursor", return_value=(px, 5)), \
                 mock.patch.object(s, "hypr", return_value=[{"x": 0}, {"x": 1920}]), mock.patch.object(s, "must") as must:
                s.goto_px(px, 5)
            self.assertEqual([c.args[0][3] for c in must.call_args_list], [step, str(-int(step))])

    def test_takeover_is_watched_from_the_first_action(self):
        s.expected_pos = None
        with mock.patch.object(s, "clients", return_value=[]), mock.patch.object(s, "cursor", side_effect=[(5, 5), (80, 5), (80, 5)]):
            s.guard()
            with self.assertRaisesRegex(s.Refused, "PAUSED"):
                s.guard()

    def answer(self, code, focus, dispatch=None):
        with mock.patch.object(s, "run", return_value=SimpleNamespace(returncode=code)), \
             mock.patch.object(s, "active_window", side_effect=focus), mock.patch.object(s, "cursor", return_value=(900, 500)), \
             mock.patch.object(s, "dispatch") as d:
            s.confirm("x")
            return d

    def test_answering_the_dialog_is_not_a_takeover(self):
        self.answer(0, ["0x1", "0x1"]).assert_not_called()
        self.assertEqual(s.expected_pos, (900, 500))

    def test_approved_keys_go_to_the_window_they_were_approved_for(self):
        self.answer(0, ["0x1", "0x2", "0x1"]).assert_called_once()
        with self.assertRaisesRegex(s.Refused, "no longer focused"):
            self.answer(0, ["0x1", "0x2", "0x2"])

    def test_deny_and_stop_both_refuse(self):
        with self.assertRaisesRegex(s.Refused, "DENIED"):
            self.answer(1, ["0x1"])
        open(s.STOP_FILE, "w").close()
        with self.assertRaisesRegex(s.Refused, "STOPPED"):
            self.answer(0, ["0x1", "0x1"])


class Tools(unittest.TestCase):
    def test_a_missing_or_failing_tool_is_an_error(self):
        with mock.patch.object(s.subprocess, "run", side_effect=FileNotFoundError):
            with self.assertRaisesRegex(s.Refused, "ydotool is not installed"):
                s.press("left", 1)
        with mock.patch.object(s.subprocess, "run", return_value=SimpleNamespace(returncode=2, stdout=b"", stderr=b"no socket")):
            with self.assertRaisesRegex(s.Refused, "no socket.*ydotoold"):
                s.press("left", 1)


if __name__ == "__main__":
    unittest.main()
