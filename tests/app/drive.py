"""Plays one person's part in the two-computer app test, by pressing the real
Baleya app's buttons through Windows UI Automation, as a screen reader would.
A headless Minecraft player (tests/clients/realm.mjs) plays the game through
the app's join address, localhost:35565.

    python tests/app/drive.py host-first <realm>   # computer A
    python tests/app/drive.py play-first <realm>   # computer B

Both run at once, on two computers, and follow each other only through what
their own app shows:

    A: hosts                              B: waits until A hosts, plays, builds
    A: waits until B has left, stops      B: waits until A has saved
    A: waits until B hosts                B: hosts
    A: plays, finds B's block             B: waits until A has left, stops

Exits 0 only if every step worked.
"""
import os
import re
import subprocess
import sys
import time
from pathlib import Path

from pywinauto import Desktop

VERSION = "1.21.1"
PLAYER = Path(__file__).resolve().parents[1] / "clients" / "realm.mjs"


def say(text):
    print(f"[{time.strftime('%H:%M:%S')}] {text}", flush=True)


def window():
    deadline = time.time() + 120
    while time.time() < deadline:
        for w in Desktop(backend="uia").windows():
            if w.window_text() == "Baleya":
                return w
        time.sleep(2)
    sys.exit("no window called Baleya appeared")


class Card:
    """A realm's card on the Realms page, found by the realm's name."""

    def __init__(self, app, realm):
        self.app = app
        self.realm = realm

    def element(self):
        for group in self.app.descendants(control_type="Group"):
            if group.window_text() == self.realm:
                return group
        return None

    def status(self):
        card = self.element()
        if card is None:
            return None
        for text in card.descendants(control_type="Text"):
            if text.element_info.automation_id.startswith("realm-status-"):
                return text.window_text()
        return None

    def wait(self, what, matches, minutes):
        say(f"waiting until {what}")
        deadline = time.time() + minutes * 60
        last = None
        while time.time() < deadline:
            status = self.status()
            if status != last:
                say(f"  {self.realm}: {status}")
                last = status
            if status is not None and matches(status):
                return status
            time.sleep(2)
        sys.exit(f"{what} did not happen within {minutes} minutes (last: {last})")

    def press(self, label):
        card = self.element()
        buttons = [b for b in card.descendants(control_type="Button") if b.window_text() == label]
        if not buttons:
            sys.exit(f"no {label} button on {self.realm}'s card")
        say(f"pressing {label}")
        try:
            buttons[0].invoke()
        except Exception:  # Not every element supports Invoke.
            buttons[0].click_input()

    def press_play(self):
        """Presses Play, unless the card says Playing already."""
        card = self.element()
        if any(b.window_text() == "Playing" for b in card.descendants(control_type="Button")):
            say("the card says Playing already")
            return
        self.press("Play")

    def agree_if_asked(self):
        """The first time a computer hosts, Baleya asks to accept the EULA."""
        deadline = time.time() + 10
        while time.time() < deadline:
            for b in self.app.descendants(control_type="Button"):
                if b.window_text() == "I agree, host":
                    say("accepting the Minecraft EULA")
                    b.invoke()
                    return
            time.sleep(1)


def play(mode, minutes):
    """Plays through the app's join address until the player passes. A new
    tunnel may not reach the host for some minutes; until then the player
    is told so, and tries again."""
    say(f"playing: {mode}")
    deadline = time.time() + minutes * 60
    while True:
        run = subprocess.run(
            ["node", str(PLAYER), "127.0.0.1", "35565", VERSION, *mode.split()],
            capture_output=True,
            text=True,
            # Stays on a while, so the host sees the visit.
            env={**os.environ, "STAY": "15"},
        )
        out = run.stdout + run.stderr
        if run.returncode == 0 and "PASS" in run.stdout:
            say(out.strip().splitlines()[-2])
            return
        if time.time() > deadline:
            sys.exit(f"the player never got through:\n{out}")
        say("  not through yet; trying again in 10 seconds")
        time.sleep(10)


def players(n):
    return lambda s: s.startswith("You're hosting") and re.search(rf"\b{n} players? online", s)


def host_first(card):
    card.wait("the realm is free", lambda s: s == "Nobody is hosting", 10)
    card.press("Host")
    card.agree_if_asked()
    card.wait("friends can join", lambda s: s.startswith("You're hosting"), 20)
    card.wait("the friend is on", players(1), 30)
    card.wait("the friend has left", players(0), 10)
    card.press("Stop")
    card.wait("the world is saved", lambda s: s == "Nobody is hosting", 10)
    card.wait("the friend hosts", lambda s: s.startswith("Hosted by"), 30)
    # Still "Playing" from hosting: localhost:35565 follows the realm to
    # whoever hosts it next, so a person would just play.
    card.press_play()
    play("find", 15)


def play_first(card):
    card.wait("the friend hosts", lambda s: s.startswith("Hosted by"), 45)
    card.press_play()
    play("build", 15)
    card.wait("the friend has saved", lambda s: s == "Nobody is hosting", 15)
    card.press("Host")
    card.agree_if_asked()
    card.wait("friends can join", lambda s: s.startswith("You're hosting"), 20)
    card.wait("the friend is on", players(1), 30)
    card.wait("the friend has left", players(0), 10)
    card.press("Stop")
    card.wait("the world is saved", lambda s: s == "Nobody is hosting", 10)


part, realm = sys.argv[1], sys.argv[2]
card = Card(window(), realm)
{"host-first": host_first, "play-first": play_first}[part](card)
say("done")
