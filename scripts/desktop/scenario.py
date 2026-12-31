#!/usr/bin/env python3
"""End-to-end scenarios for the desktop client: the real window, a real server.

    scenario.py smoke|library|uploads|all --app PATH --api URL
        [--mode url|p2p] [--host URL] [--server-id ID] [--password PW]
        [--out DIR] [--port N] [--show NAME] [--day DATE]

  --app        the app, built with `--features test-driver`
  --api        the server's URL as this machine reaches it: the steps check
               what the server holds, act as another device, and begin by
               deleting every saved position, favorite and upload there. For
               a dev stack (scripts/dev-stack.sh) only.
  --mode       how the app signs in: by the server's URL (--host, default
               --api) or over P2P (--server-id)
  --out        where the run's data, sound and screenshots go

The app plays into a file (OWNPLAYER_AUDIO_OUT) that the steps listen to, keeps
its data under --out (OWNPLAYER_DATA_DIR) and asks no keychain
(OWNPLAYER_KEYCHAIN=mock), so a run touches nothing of the user's. It needs a
display: on Linux scripts/desktop/e2e.sh brings one up. Python 3.9, no
packages.

  smoke    sign in through the form, walk down to an episode, play it and
           hear it, scrub by chapter (when it has chapters: --chapters says it
           must) and along the timeline, pause, lose the player session to
           another device
           and take it back, the status dialog, a second launch, start again
           and resume, sign out
  library  sign in by launch arguments, Continue listening and taking an
           episode out of it, favorites and a favorite's recent episodes,
           marking an episode as completed
  uploads  upload files, play one and find it where it was left, in the list
           and after a restart, play an MP3 to its end, delete them
"""

import argparse
import array
import json
import math
import os
import re
import shutil
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from driver import App, DriverError  # noqa: E402

API_BASE = "/api/v1"
REPOSITORY = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
# What the app plays into its file: player.rs FILE_RATE, FILE_CHANNELS.
RATE = 48_000
CHANNELS = 2

# There the app goes on without its window, and Cmd+Q or its tray icon quits it.
RUNS_WITHOUT_WINDOW = sys.platform in ("darwin", "win32")


class Failed(Exception):
    pass


class Run:
    def __init__(self, options):
        self.o = options
        self.out = os.path.abspath(options.out)
        self.data = os.path.join(self.out, "data")
        self.audio = os.path.join(self.out, "audio.f32")
        self.app = App(options.port)
        self.process = None
        self.token = None
        self.log = None

    # ---- Reporting ----

    def say(self, text):
        print(text, flush=True)

    def check(self, condition, what):
        if not condition:
            raise Failed(what)
        self.say(f"ok: {what}")

    def wait_until(self, test, what, seconds=20):
        deadline = time.time() + seconds
        while True:
            value = test()
            if value:
                return value
            if time.time() > deadline:
                raise Failed(f"timed out after {seconds} s waiting for {what}")
            time.sleep(0.25)

    def shot(self, name):
        try:
            self.app.screenshot(os.path.join(self.out, f"{name}.png"))
        except (DriverError, OSError) as error:
            self.say(f"(no screenshot {name}: {error})")

    # ---- The server, as another device ----

    def api(self, method, path, body=None, session=None, token=True):
        headers = {"Content-Type": "application/json"}
        if token and self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        if session:
            headers["X-Player-Session"] = session
        data = json.dumps(body).encode() if body is not None else (b"" if method == "POST" else None)
        request = urllib.request.Request(
            f"{self.o.api.rstrip('/')}{API_BASE}/{path}", data, headers, method=method)
        # A proxy from the environment has no business on the way to a dev stack.
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        try:
            with opener.open(request, timeout=30) as response:
                text = response.read().decode()
        except urllib.error.HTTPError as error:
            raise Failed(f"{method} {path}: {error.code} {error.read().decode()[:200]}") from None
        return json.loads(text) if text else {}

    def connect_api(self):
        self.token = self.api("POST", "auth/login", {"password": self.o.password}, token=False)["token"]

    def all_episodes(self):
        episodes = []
        for station in self.api("GET", "shows/stations")["stations"]:
            for show in self.api("GET", f"shows/stations/{station['id']}/shows")["shows"]:
                for month in self.api("GET", f"shows/{show['id']}/months")["months"]:
                    episodes += self.api(
                        "GET", f"shows/{show['id']}/months/{month['year']}/{month['month']}/episodes")["episodes"]
        return episodes

    def clear_server(self):
        """Delete every saved position, favorite and upload: a dev stack only."""
        session = self.api("POST", "player/session/claim")["session_token"]
        # Not the in-progress list: it leaves out an episode in its last 30 s.
        for episode in self.all_episodes():
            self.api("DELETE", f"player/episodes/{episode['id']}/progress", session=session)
        for favorite in self.api("GET", "shows/favorites")["favorites"]:
            self.api("DELETE", f"shows/{favorite['id']}/favorite")
        for upload in self.uploads():
            self.api("DELETE", f"uploads?key={urllib.parse.quote(upload['key'], safe='')}")

    def uploads(self):
        return self.api("GET", "uploads")["uploads"]

    def download_episode(self, episode_id, path):
        """Save an episode's audio at `path` plus the extension of its type,
        and return that."""
        request = urllib.request.Request(
            f"{self.o.api.rstrip('/')}{API_BASE}/shows/episodes/{episode_id}/audio",
            headers={"Authorization": f"Bearer {self.token}"})
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        with opener.open(request, timeout=30) as response:
            path += ".ogg" if "ogg" in response.headers["Content-Type"] else ".m4a"
            with open(path, "wb") as file:
                shutil.copyfileobj(response, file)
        return path

    # ---- The app ----

    def reset_data(self):
        shutil.rmtree(self.data, ignore_errors=True)

    def start_app(self, arguments=()):
        os.makedirs(self.out, exist_ok=True)
        environment = dict(os.environ)
        environment.update({
            "OWNPLAYER_DATA_DIR": self.data,
            "OWNPLAYER_AUDIO_OUT": self.audio,
            "OWNPLAYER_KEYCHAIN": "mock",
            "OWNPLAYER_TEST_PORT": str(self.o.port),
        })
        open(self.audio, "wb").close()
        self.log = open(os.path.join(self.out, "app.log"), "ab")
        self.process = subprocess.Popen(
            [self.o.app, *arguments], env=environment, stdout=self.log, stderr=subprocess.STDOUT)
        self.app.close()
        self.app.wait_reachable(60)

    def stop_app(self):
        self.app.close()
        if self.process is not None:
            self.process.terminate()
            try:
                self.process.wait(10)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(10)
            self.process = None
        if self.log is not None:
            self.log.close()
            self.log = None

    def launch_again(self):
        """A second launch, which leaves to the app that runs."""
        second = subprocess.Popen([self.o.app], env={
            **os.environ, "OWNPLAYER_DATA_DIR": self.data, "OWNPLAYER_KEYCHAIN": "mock"},
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            second.wait(30)
        except subprocess.TimeoutExpired:
            second.kill()
            raise Failed("a second launch did not end by itself") from None

    def visible(self):
        return self.app.call("window")["visible"]

    def close_while_playing(self):
        """Closing the window ends nothing that plays, or asks first."""
        app = self.app
        app.call("close")
        if RUNS_WITHOUT_WINDOW:
            self.wait_until(lambda: not self.visible(), "the window to close")
            self.hear_sound("closed", 3)
            self.launch_again()
            self.wait_until(self.visible, "the window to come back")
            self.say("ok: closing the window plays on, and a second launch brings it back")
            return
        app.find("PrimaryButton")
        self.shot("quit-while-playing")
        app.click("CloseButton")
        app.wait_gone("PrimaryButton")
        self.hear_sound("not-quit", 3)
        self.check(self.process.poll() is None and self.visible(), "closing while it plays asks first")

    def quit_while_uploading(self, large):
        """Quitting asks first on every system: the upload would be lost."""
        app = self.app
        app.call("upload", paths=[large])
        sending = self.wait_until(lambda: self.rows("SendingDismiss_"), "the large file to be on its way")[0]
        app.call("close")
        if RUNS_WITHOUT_WINDOW:
            self.wait_until(lambda: not self.visible(), "the window to close")
            app.call("quit")
            self.wait_until(self.visible, "the window to come back with the question")
        app.find("PrimaryButton")
        self.shot("quit-while-uploading")
        app.click("CloseButton")
        app.wait_gone("PrimaryButton")
        self.check(self.process.poll() is None and self.visible() and app.exists(sending),
                   "quitting while a file is uploaded asks first, and Keep uploading goes on with it")
        app.click(sending)
        app.wait_gone(sending)

    def quit_unasked(self, paused_at):
        """The app ends at once: with nothing to lose where closing it quits, and
        while it plays where quitting is a choice of its own. Where it was left."""
        app = self.app
        left_at = paused_at
        if RUNS_WITHOUT_WINDOW:
            app.invoke("PlayerPlayPause")
            app.wait_text("PlayerPlayPause", "^Pause$")
            time.sleep(4)
            left_at, _ = self.bar_position()
            self.check(left_at > paused_at, "it plays when it is quit")
            app.call("close")
            self.wait_until(lambda: not self.visible(), "the window to close")
        app.call("quit" if RUNS_WITHOUT_WINDOW else "close")
        try:
            status = self.process.wait(20)
        except subprocess.TimeoutExpired:
            raise Failed("the app did not quit") from None
        self.check(status == 0, "quitting while it plays asks nothing" if RUNS_WITHOUT_WINDOW
                   else "closing while nothing plays asks nothing")
        return left_at

    def sign_in_arguments(self):
        arguments = ["-auth.token", self.token]
        if self.o.mode == "p2p":
            return ["-auth.mode", "p2p", "-auth.p2p.serverID", self.o.server_id, *arguments]
        return ["-auth.mode", "url", "-auth.host", self.o.host, *arguments]

    def sign_in_through_the_form(self):
        app = self.app
        app.find("LoginSubmit", 30)
        if self.o.mode == "p2p":
            app.invoke("LoginModeP2P")
            app.set_value("LoginServerId", self.o.server_id)
        else:
            app.invoke("LoginModeUrl")
            app.set_value("LoginHost", self.o.host)
        app.set_value("LoginPassword", self.o.password)
        self.shot("login")
        # With the pointer, as most of what follows: the mouse meets what lies
        # over a control, which its accessibility action does not.
        app.click("LoginSubmit")

    # ---- Reading the screen ----

    def rows(self, prefix):
        return [i for i in self.app.ids() if i.startswith(prefix)]

    def open_row(self, prefix, name=None):
        """Open the first row of a list, or the one whose label has `name`."""
        def pick():
            for row in self.rows(prefix):
                found = self.app.find_all(row)
                if found and (not name or name in found[0]["label"]):
                    return row, found[0]["label"]
            return None
        row, label = self.wait_until(pick, f"a row {prefix}* {name or ''}", 30)
        self.app.click(row)
        return label

    def wait_page(self, title, row_prefix, shot):
        self.app.wait_text("PageTitle", f"^{re.escape(title)}$", 30)
        self.wait_until(lambda: self.rows(row_prefix), f"the rows of {title}", 30)
        self.shot(shot)

    @staticmethod
    def seconds(clock):
        total = 0
        for part in clock.strip().lstrip("-").split(":"):
            total = total * 60 + int(part)
        return total

    def bar_position(self, seconds=20):
        """Where the player bar says the track is, and that with its length."""
        elapsed = self.app.wait_text("PlayerElapsed", r"^\d+:\d\d$", seconds)
        duration = self.app.wait_text("PlayerDuration", r"^\d+:\d\d$", seconds)
        return self.seconds(elapsed), f"{elapsed} / {duration}"

    # ---- Listening ----

    def listen(self, seconds):
        """(peak, Hz) of what the app plays over the next `seconds`."""
        time.sleep(seconds + 0.3)
        wanted = int(seconds * RATE) * CHANNELS * 4
        size = os.path.getsize(self.audio)
        size -= size % (CHANNELS * 4)
        with open(self.audio, "rb") as file:
            file.seek(max(0, size - wanted))
            samples = array.array("f")
            samples.frombytes(file.read(min(size, wanted)))
        if sys.byteorder != "little":
            samples.byteswap()
        left = samples[::CHANNELS]
        if not left:
            return 0.0, 0.0
        peak = max(abs(value) for value in left)
        crossings = sum(1 for a, b in zip(left, left[1:]) if a < 0 <= b)
        return peak, crossings * RATE / len(left)

    def hear_sound(self, name, seconds=4):
        peak, hz = self.listen(seconds)
        self.check(peak > 0.02 and hz > 100, f"{name} is a tone (peak {peak:.3f}, {hz:.0f} Hz)")

    def hear_silence(self, name, seconds=3):
        # What the player had already handed on still comes out.
        time.sleep(1)
        peak, _ = self.listen(seconds)
        self.check(peak < 0.005, f"{name} is silent (peak {peak:.4f})")

    def narrow_window(self, title):
        """The sidebar is a rail of icons in a narrow window, and the top bar keeps the page's name."""
        app = self.app
        wide = app.call("window")["width"]
        app.call("resize", width=520, height=640)
        time.sleep(1)
        if app.call("window")["width"] >= wide:
            self.say("(the window did not resize here: the narrow sidebar is not checked)")
            return
        app.wait_gone("SidebarTitle")
        self.check(app.text("NavStations") == "Stations" and app.text("PageTitle") == title
                   and not app.exists("Crumb_0") and app.exists("Crumb_3"),
                   f"a narrow window keeps the sidebar's entries, the page's name and the one "
                   f"under it ({app.text('Crumb_3')})")
        self.shot("narrow")
        app.call("resize", width=900, height=820)
        app.find("SidebarTitle")

    def narrow_bar(self):
        """A narrow window still says where the track is and lets it be moved: the timeline is under the buttons."""
        app = self.app
        wide = app.call("window")["width"]
        app.call("resize", width=520, height=640)
        time.sleep(1)
        if app.call("window")["width"] >= wide:
            self.say("(the window did not resize here: the narrow player bar is not checked)")
            return
        app.wait_gone("SidebarTitle")
        app.set_value("PlayerTimelineSlider", 0.25)
        time.sleep(2)
        elapsed = self.seconds(app.text("PlayerElapsed"))
        duration = self.seconds(app.text("PlayerDuration"))
        self.check(abs(elapsed - duration / 4) <= 6,
                   f"a narrow window keeps the timeline and its clocks "
                   f"({app.text('PlayerElapsed')} of {app.text('PlayerDuration')})")
        self.shot("narrow-playing")
        app.set_value("PlayerTimelineSlider", 0.5)
        app.call("resize", width=900, height=820)
        app.find("SidebarTitle")
        time.sleep(2)

    # ---- Scenarios ----

    def smoke(self):
        app = self.app
        self.reset_data()
        self.connect_api()
        self.clear_server()
        self.start_app()
        self.sign_in_through_the_form()

        # ---- Browse ----
        # It starts on Home; the sidebar leads to the stations.
        app.wait_text("PageTitle", "^Home$", 60)
        self.check(not self.rows("Station_") and app.text("NavStations") == "Stations",
                   "Home lists no stations: the sidebar leads to them")
        self.shot("home")
        app.click("NavStations")
        self.wait_page("Stations", "Station_", "stations")
        station = self.open_row("Station_", self.o.station)
        self.wait_page(station, "Show_", "shows")
        show = self.open_row("Show_", self.o.show)
        self.wait_page(show, "Month_", "months")
        month = self.open_row("Month_")
        self.wait_page(month, "Episode_", "episodes")
        day = self.open_row("Episode_", self.o.day)
        # The page is named by its date, and the top bar says where it is.
        date = day.split()[0]
        app.wait_text("PageTitle", f"^{re.escape(date)}$")
        trail = [app.text(f"Crumb_{index}") for index in range(4)]
        self.check(trail == ["Stations", station, show, month],
                   f"the top bar leads back: {' › '.join(trail)} › {date}")
        self.narrow_window(date)
        app.find("EpisodePlay")
        self.check(app.text("EpisodeName") == show and app.text("EpisodeLine").startswith(date)
                   and app.text("EpisodeStation") == station.upper(),
                   f"the details are of {show}, {app.text('EpisodeLine')} ({station}, {month})")
        header = [app.text(f"Episode{part}") for part in ("Station", "Name", "Line")]
        self.wait_until(lambda: app.exists("EpisodeChapter_0") or app.exists("EpisodeNoChapters"),
                        "the chapters, or their absence")
        has_chapters = app.exists("EpisodeChapter_0")
        if self.o.chapters:
            self.check(has_chapters, f"{show} {date} has chapters, as --chapters says it must")
        listed = [app.find_all(row)[0]["label"] for row in self.rows("EpisodeChapter_")]
        if has_chapters:
            self.say(f"ok: the episode's page lists its chapters ({', '.join(listed)})")
        self.shot("episode")

        # ---- Play ----
        app.click("EpisodePlay")
        # A new sign-in holds no player session: the player bar offers to claim it.
        app.wait_text("PlayerTakeOver", "^Start playback$", 60)
        app.click("PlayerTakeOver")
        app.wait_text("PlayerPlayPause", "^Pause$", 90)
        # Now playing is a page: the header over it and the bar under it stay.
        self.check(app.text("PageTitle") == "Now playing" and app.exists("MenuStatus")
                   and app.text("PlayerTrackName") == show,
                   "Now playing opens between the header and the player bar")
        self.say(f"playing: {app.text('PlayerName')}, {app.text('PlayerLine')}, "
                 f"{app.text('PlayerFormat')}")
        self.check([app.text(f"Player{part}") for part in ("Station", "Name", "Line")] == header,
                   "Now playing shows the track as the episode's page does")
        self.hear_sound("playing")
        self.shot("playing")

        # ---- Scrub ----
        if has_chapters:
            buttons = [app.find_all(row)[0]["label"] for row in self.rows("PlayerChapter_")]
            self.check(len(buttons) == len(listed) and all(a in b for a, b in zip(listed, buttons)),
                       f"Now playing lists the same chapters, to seek by ({'; '.join(buttons)})")
            # Start near the beginning.
            app.set_value("PlayerTimelineSlider", 0.01)
            time.sleep(3)
            first = app.text("PlayerChapterTitle")
            at = self.seconds(app.text("PlayerChapterElapsed"))
            self.check(first.startswith("Chapter 1 of") and 3 <= at <= 12,
                       f"the chapter scrubber follows playback ({first}, {app.text('PlayerChapterElapsed')})")
            app.invoke("PlayerNextChapter")
            self.wait_until(lambda: app.text("PlayerChapterTitle") != first, "Next chapter to show another chapter")
            second = app.text("PlayerChapterTitle")
            self.say(f"ok: Next chapter shows another chapter ({second}) without seeking")
            minimum, maximum, _ = app.slider("PlayerChapterSlider")
            target = round((minimum + maximum) / 2)
            app.set_value("PlayerChapterSlider", target)
            time.sleep(2)
            at = self.seconds(app.text("PlayerChapterElapsed"))
            self.check(target <= at <= target + 6,
                       f"moving the chapter scrubber seeks into {second} (to {target} s, now {at} s)")
            self.shot("chapter-view")
            app.invoke("PlayerChapter_0")
            time.sleep(2)
            self.check(app.text("PlayerChapterTitle") == first,
                       "clicking the first chapter of the list goes back to it")
            # Shortcuts: next chapter and back, without the pointer.
            app.key("]", "control")
            self.check(app.text("PlayerChapterTitle") == second, "Ctrl+] shows the next chapter")
            app.key("[", "control")
            self.check(app.text("PlayerChapterTitle") == first, "Ctrl+[ goes back")
        app.set_value("PlayerTimelineSlider", 0.5)
        time.sleep(2)
        elapsed = self.seconds(app.text("PlayerElapsed"))
        duration = self.seconds(app.text("PlayerDuration"))
        self.check(duration > 0 and abs(elapsed - duration / 2) <= 6,
                   f"the timeline seeks to the middle ({app.text('PlayerElapsed')} of {app.text('PlayerDuration')})")
        self.shot("timeline")
        self.narrow_bar()
        app.click("PlayerForward30")
        time.sleep(1)
        self.check(self.seconds(app.text("PlayerElapsed")) >= elapsed + 28,
                   f"+30 s skips ahead ({app.text('PlayerElapsed')})")
        app.key("left", "control")
        time.sleep(1)
        at = self.seconds(app.text("PlayerElapsed"))
        self.check(elapsed + 12 <= at <= elapsed + 22, f"Ctrl+Left skips back 15 s ({app.text('PlayerElapsed')})")
        self.hear_sound("after-seeking", 3)

        # ---- Pause ----
        app.key("p", "control")
        app.wait_text("PlayerPlayPause", "^Play$")
        self.say("ok: Ctrl+P pauses")
        self.hear_silence("paused")
        paused_at = self.seconds(app.text("PlayerElapsed"))
        self.shot("paused")

        # ---- The server has the position ----
        def saved():
            for episode in self.api("GET", "player/in-progress")["episodes"]:
                if abs(episode["position_ms"] / 1000 - paused_at) <= 2:
                    return episode
            return None
        held = self.wait_until(saved, f"the server to hold the paused position ({paused_at} s)", 20)
        self.say(f"ok: the server holds {held['show_name']} {held['aired_on']} at {held['position_ms'] // 1000} s")

        # ---- Another device takes the session while this one is paused ----
        self.api("POST", "player/session/claim")
        # Play asks the server first: nothing is played on a session that is gone.
        app.invoke("PlayerPlayPause")
        app.wait_text("PlayerTakeOver", "^Take over and play$", 20)
        peak, _ = self.listen(2)
        self.check(peak < 0.005,
                   f"Play on a session another device took plays nothing (peak {peak:.4f}) and offers Take over")
        app.invoke("PlayerTakeOver")
        app.wait_text("PlayerPlayPause", "^Pause$", 60)

        # ---- Another device takes the session while this one plays ----
        self.api("POST", "player/session/claim")
        # The app learns of it from its next progress write, within 5 s.
        app.find("PlayerTakeOver", 40)
        self.check("Another device is playing" in app.text("PlayerStatus"),
                   "displaced: the player says another device is playing")
        self.hear_silence("displaced")
        self.shot("displaced")
        app.key("t", "control")
        app.wait_text("PlayerPlayPause", "^Pause$", 60)
        self.say("ok: Ctrl+T takes over")
        self.hear_sound("taken-over", 3)
        self.close_while_playing()
        app.invoke("PlayerPlayPause")
        app.wait_text("PlayerPlayPause", "^Play$")
        paused_at = self.seconds(app.text("PlayerElapsed"))

        # ---- Leaving Now playing, and the status dialog ----
        app.key("escape")
        app.wait_text("PageTitle", f"^{re.escape(date)}$")
        _, progress = self.bar_position()
        self.check(app.text("PlayerSessionBadge") == "Active" and not app.exists("PlayerName"),
                   f"Escape leaves Now playing for the episode's page; the bar stays: "
                   f"{app.text('PlayerTrackName')}, {progress}, Active")
        self.shot("player-bar")
        # The bar's own block opens the page again, and Back leaves it.
        app.click("PlayerOpen")
        app.wait_text("PageTitle", "^Now playing$")
        app.click("NavBack")
        app.wait_text("PageTitle", f"^{re.escape(date)}$")
        self.say("ok: the bar opens Now playing, and Back leaves it")
        # A crumb leads straight back to its page.
        app.click("Crumb_2")
        self.wait_page(show, "Month_", "crumb")
        self.check(not app.exists("Crumb_2") and app.text("Crumb_1") == station,
                   f"the show's crumb leads back to its months, under {station}")
        app.click("MenuStatus")
        server_version = app.wait_text("StatusServerVersion", r"^\d+\.", 30)
        self.say(f"status: app {app.text('StatusAppVersion')}, server {server_version}, "
                 f"last synced {app.text('StatusLastSynced')}, {app.text('StatusConnectionValue')}")
        if self.o.mode == "p2p":
            app.wait_text("StatusP2PState", "^Connected$", 20)
            self.wait_until(lambda: self.rows("StatusPath_"), "a path of the P2P connection")
            connected_for = app.wait_text("StatusP2PConnectedFor", r"^(\d+[dhm] )*\d+[dhms]$")
            self.check(not app.exists("StatusP2PPreviousConnection"),
                       "the status dialog: no previous connection while there is one")
            paths = "; ".join(app.text(row) for row in self.rows("StatusPath_"))
            self.say(f"ok: P2P connected for {connected_for} over: {paths}")
        self.shot("status")
        app.click("CloseButton")
        app.wait_gone("StatusServerVersion")

        # ---- A second launch leaves to the one that runs, and shows its window ----
        app.call("minimize")
        # Where no window manager runs (a bare X server) nothing minimizes.
        time.sleep(1)
        minimized = app.call("window")["minimized"]
        self.launch_again()
        self.say("ok: a second launch ends by itself")
        if minimized:
            self.wait_until(lambda: not app.call("window")["minimized"], "the running app's window to come back")
            self.say("ok: and the running app's window is back")
        else:
            self.say("(the window did not minimize here: its coming back is not checked)")
        self.check(self.process.poll() is None and app.text("PlayerSessionBadge") == "Active",
                   "the first instance is as it was")
        self.shot("second-launch")

        # ---- Start again: the sign-in, the episode and the session are still there ----
        left_at = self.quit_unasked(paused_at)
        self.stop_app()
        self.start_app()
        app.wait_text("PageTitle", "^Home$", 90)
        resume_at, resume_text = self.bar_position(30)
        self.check(abs(resume_at - left_at) <= 2,
                   f"after a restart the player bar shows where it was left ({resume_text})")
        app.wait_text("PlayerSessionBadge", "^Active$", 30)
        self.wait_until(lambda: self.rows("InProgress_"), "the episode under Continue listening", 30)
        self.shot("restarted")
        app.invoke("PlayerPlayPause")
        # Playing an episode that is not loaded yet opens Now playing, as starting one does.
        app.wait_text("PlayerPlayPause", "^Pause$", 60)
        app.wait_text("PageTitle", "^Now playing$")
        self.hear_sound("resumed", 3)
        app.key("b", "control")
        app.wait_text("PageTitle", "^Home$")
        now, text = self.bar_position()
        self.check(resume_at <= now <= resume_at + 15, f"it resumes from there ({text})")
        app.invoke("PlayerPlayPause")
        app.wait_text("PlayerPlayPause", "^Play$")

        # ---- Start again after another device took the session ----
        self.stop_app()
        self.api("POST", "player/session/claim")
        self.start_app()
        app.wait_text("PageTitle", "^Home$", 90)
        # Nobody asked for what the last run left in the bar to play.
        app.wait_text("PlayerTakeOver", "^Take over$", 30)
        app.click("PlayerTakeOver")
        app.wait_text("PlayerSessionBadge", "^Active$", 30)
        self.hear_silence("taking over after a restart")
        self.check(app.text("PlayerPlayPause") == "Play" and app.text("PageTitle") == "Home",
                   "taking over after a restart plays nothing until Play is pressed")

        # ---- Sign out ----
        app.invoke("MenuSignOut")
        app.invoke("PrimaryButton")
        app.find("LoginSubmit")
        self.shot("signed-out")
        self.check(not os.path.exists(os.path.join(self.data, "playback-snapshot.json")),
                   "signing out removes the playback snapshot")
        self.stop_app()

    def library(self):
        app = self.app
        self.reset_data()
        self.connect_api()
        self.clear_server()

        # ---- Another device leaves an episode half played ----
        station = self.api("GET", "shows/stations")["stations"][0]["id"]
        show = self.api("GET", f"shows/stations/{station}/shows")["shows"][0]
        month = self.api("GET", f"shows/{show['id']}/months")["months"][0]
        episode = self.api(
            "GET", f"shows/{show['id']}/months/{month['year']}/{month['month']}/episodes")["episodes"][0]
        elsewhere = self.api("POST", "player/session/claim")["session_token"]
        self.api("POST", f"player/episodes/{episode['id']}/progress",
                 {"position_ms": 30000, "duration_ms": 180000, "completed": False}, session=elsewhere)
        self.say(f"{show['name']} of {episode['aired_on']} (episode {episode['id']}) is 30 s in, from another device")

        self.start_app(self.sign_in_arguments())
        app.wait_text("PageTitle", "^Home$", 90)

        # ---- Continue listening ----
        card = f"InProgress_{episode['id']}"
        self.check(show["name"] in app.text(card, 30), f"Continue listening shows {show['name']}")
        self.shot("continue-listening")
        # Home asks for its rails again every 15 s.
        time.sleep(20)
        self.check(app.exists(card), "asking for the rails again leaves the card in place")

        # Without the player session nothing may be changed: the app says so.
        remove = f"InProgressRemove_{episode['id']}"
        app.invoke(remove)
        app.find("CloseButton")
        self.shot("no-session")
        app.invoke("CloseButton")
        app.wait_gone("CloseButton")
        self.check(app.exists(card), "without the player session the episode stays")

        app.wait_text("PlayerTakeOver", "^Take over$")
        app.click("PlayerTakeOver")
        app.wait_text("PlayerSessionBadge", "^Active$", 30)
        app.click(remove)
        app.find("SecondaryButton")
        self.shot("remove")
        app.click("SecondaryButton")
        app.wait_gone(card)
        app.find("InProgressEmpty")
        self.check(not self.api("GET", "player/in-progress")["episodes"],
                   "Delete progress removes the position from the server")

        # ---- Favorites ----
        app.click("NavStations")
        app.invoke(f"Station_{station}")
        app.wait_text("PageTitle", f"^{re.escape(station)}$")
        star = f"ShowFavorite_{show['id']}"
        self.check(app.text(star) == "Favorite show", f"{show['name']} is not a favorite yet")
        app.click(star)
        app.wait_text(star, "^Unfavorite show$")
        self.wait_until(
            lambda: any(f["id"] == show["id"] for f in self.api("GET", "shows/favorites")["favorites"]),
            "the server to hold the favorite")
        self.shot("favorite")
        app.invoke("NavHome")
        favorite = f"Favorite_{show['id']}"
        app.find(favorite, 30)
        self.say(f"ok: {show['name']} is under Favorites")
        self.shot("home-favorite")

        app.invoke(favorite)
        app.wait_text("PageTitle", f"^{re.escape(show['name'])}$")
        app.find(f"Episode_{episode['id']}", 30)
        self.shot("recent-episodes")

        # ---- Mark as completed ----
        app.invoke(f"Episode_{episode['id']}")
        app.wait_text("PageTitle", f"^{re.escape(episode['aired_on'])}$")
        self.check(app.text("Crumb_0") == "Home" and app.text("Crumb_1") == show["name"],
                   f"opened from a favorite, it is under Home › {show['name']}")
        app.click("EpisodeMarkCompleted")
        app.find("EpisodeCompleted", 30)
        self.shot("completed")
        self.wait_until(
            lambda: any(e["id"] == episode["id"] for e in self.api("GET", "player/recent-completed")["episodes"]),
            "the server to hold the completion")
        app.key("0", "control")
        self.check(show["name"] in app.text(f"Completed_{episode['id']}", 30),
                   f"Ctrl+0 goes home, and Recently completed shows {show['name']}")
        self.shot("home-completed")

        # ---- Unfavorite ----
        app.key("s", "control")
        app.invoke(f"Station_{station}")
        app.invoke(star)
        app.wait_text(star, "^Favorite show$")
        app.invoke("NavHome")
        app.wait_text("PageTitle", "^Home$")
        app.wait_gone(favorite)
        self.say("ok: unfavoriting takes the show off Home")

        self.stop_app()
        self.clear_server()

    def uploads_page(self):
        """Files of the user's own. The system's dialog to choose them is out
        of a script's reach: the test driver hands over the paths instead."""
        app = self.app
        self.reset_data()
        self.connect_api()
        self.clear_server()

        # What to upload: an episode's audio under another name, a short MP3
        # and a file that is no audio.
        files = os.path.join(self.out, "files")
        os.makedirs(files, exist_ok=True)
        long = self.download_episode(self.all_episodes()[0]["id"], os.path.join(files, "戲曲 & memo"))
        short, other = (os.path.join(files, name) for name in ("steps.mp3", "notes.txt"))
        shutil.copyfile(os.path.join(REPOSITORY, "crates", "ownplayer-desktop-audio", "testdata", "steps.mp3"), short)
        with open(other, "w", encoding="utf-8") as file:
            file.write("not audio")

        self.start_app(self.sign_in_arguments())
        app.wait_text("PageTitle", "^Home$", 90)
        app.click("NavUploads")
        app.wait_text("PageTitle", "^Uploads$")
        app.find("UploadsChoose")
        self.shot("uploads-empty")

        # ---- Upload ----
        app.call("upload", paths=[long, other])
        self.wait_until(lambda: self.rows("Upload_"), "the first upload", 60)
        # Uploads of one second are in the order of their names.
        time.sleep(1.1)
        app.call("upload", paths=[short])
        rows = self.wait_until(lambda: len(self.rows("Upload_")) == 2 and self.rows("Upload_"), "two uploads", 60)
        held = self.uploads()
        # The server lists the oldest first, the page the newest.
        self.check([f"Upload_{u['key']}" for u in reversed(held)] == rows
                   and [u["filename"] for u in held] == [os.path.basename(long), os.path.basename(short)],
                   "both files are on the server and listed newest first")
        short_row, long_row = rows
        self.check(re.search(r"^steps\.mp3, Uploaded \d{4}-\d\d-\d\d \d\d:\d\d$", app.text(short_row)),
                   f"a row has the name and the upload date ({app.text(short_row)})")
        refused = self.wait_until(lambda: self.rows("SendingStatus_"), "the file that is no audio")
        self.check(len(refused) == 1 and "Not a supported type" in app.text(refused[0]),
                   f"the file that is no audio is refused: {app.text(refused[0])}")
        self.shot("uploads")
        app.click(refused[0].replace("Status", "Dismiss"))
        app.wait_gone(refused[0])
        large = os.path.join(files, "large.mp3")
        with open(large, "wb") as file:
            file.truncate(2 << 30)
        self.quit_while_uploading(large)
        os.remove(large)
        self.check(len(self.uploads()) == 2, "a cancelled upload leaves nothing on the server")

        # ---- Play ----
        app.click(long_row)
        app.click("PlayerTakeOver")
        app.wait_text("PlayerPlayPause", "^Pause$", 90)
        self.check(app.text("PlayerName") == os.path.basename(long), "the player shows the file's name")
        self.hear_sound("the upload", 3)
        app.set_value("PlayerTimelineSlider", 0.5)
        time.sleep(2)
        app.key("p", "control")
        app.wait_text("PlayerPlayPause", "^Play$")
        left_at = self.seconds(app.text("PlayerElapsed"))
        self.shot("upload-player")
        app.click("PlayerEpisodeDetails")
        text = app.wait_text(long_row, r"\d+:\d\d / \d+:\d\d$")
        self.check(abs(self.seconds(re.search(r"(\d+:\d\d) / ", text)[1]) - left_at) <= 2,
                   f"its row shows how far it was played ({text})")
        self.wait_until(lambda: abs(self.uploads()[0]["position_ms"] / 1000 - left_at) <= 2,
                        f"the server to hold the position ({left_at} s)")
        self.shot("uploads-progress")

        # ---- Start again ----
        self.stop_app()
        # The launch arguments hold for one run.
        self.start_app(self.sign_in_arguments())
        app.wait_text("PageTitle", "^Home$", 90)
        resume_at, text = self.bar_position(30)
        self.check(app.text("PlayerTrackName") == os.path.basename(long) and abs(resume_at - left_at) <= 2,
                   f"after a restart the player bar has the upload where it was left ({text})")
        app.wait_text("PlayerSessionBadge", "^Active$", 30)
        app.find("NavUploads", 30)
        app.key("u", "control")
        app.wait_text("PageTitle", "^Uploads$")
        self.check(re.search(r"\d+:\d\d / \d+:\d\d$", app.text(long_row, 30)), "and so does its row")

        # ---- An MP3, to its end ----
        app.click(short_row)
        app.wait_text("PlayerPlayPause", "^Pause$", 60)
        self.hear_sound("the MP3", 1.5)
        self.wait_until(lambda: self.uploads()[1]["completed"], "the server to hold that the MP3 was played")
        app.key("escape")
        app.wait_text(short_row, "Completed")
        self.say("ok: the MP3 was played to its end, and its row says so")
        self.check(re.search(r"\d+:\d\d / \d+:\d\d$", app.text(long_row)),
                   "the other's row still shows how far it was played")
        self.shot("uploads-completed")

        # ---- Delete ----
        app.click(short_row.replace("Upload_", "UploadDelete_"))
        app.find("PrimaryButton")
        self.shot("upload-delete")
        app.click("CloseButton")
        app.wait_gone("CloseButton")
        self.check(app.exists(short_row) and len(self.uploads()) == 2, "Cancel deletes nothing")
        app.click(short_row.replace("Upload_", "UploadDelete_"))
        app.click("PrimaryButton")
        app.wait_gone(short_row)
        self.check([u["filename"] for u in self.uploads()] == [os.path.basename(long)],
                   "Delete takes the file from the server")
        app.wait_text("PlayerTrackName", "^Nothing loaded$")
        self.say("ok: and out of the player")
        app.key("down", "control")
        app.key("d", "control", "shift")
        app.find("PrimaryButton")
        app.key("return", "control")
        app.wait_gone(long_row)
        self.check(not self.uploads(), "Ctrl+Shift+D and Ctrl+Return delete the selected one")

        self.stop_app()
        self.clear_server()


SCENARIOS = {"smoke": Run.smoke, "library": Run.library, "uploads": Run.uploads_page}


def main():
    # Show names are Chinese, and a Windows console's own encoding has none.
    for stream in (sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8", errors="replace")
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("scenario", choices=[*SCENARIOS, "all"])
    parser.add_argument("--app", required=True)
    parser.add_argument("--api", required=True)
    parser.add_argument("--mode", choices=["url", "p2p"], default="url")
    parser.add_argument("--host")
    parser.add_argument("--server-id")
    parser.add_argument("--password", default="dev-stack")
    parser.add_argument("--out", default="tmp/desktop-e2e")
    parser.add_argument("--port", type=int, default=9315)
    parser.add_argument("--station", help="the station to open in smoke (part of its name); the first otherwise")
    parser.add_argument("--show", help="the show to open in smoke; the first otherwise")
    parser.add_argument("--day", help="the episode to open in smoke, by date; the first otherwise")
    parser.add_argument("--chapters", action="store_true",
                        help="the episode opened in smoke must have chapters: fail if it has none")
    options = parser.parse_args()
    options.host = options.host or options.api
    if options.mode == "p2p" and not options.server_id:
        parser.error("--mode p2p needs --server-id")
    options.app = os.path.abspath(options.app)

    run = Run(options)
    os.makedirs(run.out, exist_ok=True)
    names = list(SCENARIOS) if options.scenario == "all" else [options.scenario]
    for name in names:
        print(f"==== {name} ({options.mode}) ====", flush=True)
        try:
            SCENARIOS[name](run)
        except (Failed, DriverError) as error:
            print(f"FAILED: {error}", flush=True)
            run.shot(f"failed-{name}")
            run.stop_app()
            return 1
        finally:
            run.stop_app()
        print(f"==== {name} ({options.mode}) passed ====", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
