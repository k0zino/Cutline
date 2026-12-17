#!/usr/bin/python3
"""GNOME window for the local Cutline service."""

import json
from pathlib import Path
import re
import sys

import gi

gi.require_version("Adw", "1")
gi.require_version("Gtk", "4.0")
gi.require_version("WebKit", "6.0")
from gi.repository import Adw, Gdk, Gio, GLib, Gtk, WebKit

APP_ID = "local.cutline.Cutline"
ROOT = Path(__file__).resolve().parent
DATA = Path(GLib.get_user_data_dir()) / "cutline"
STATE = Path(GLib.get_user_state_dir()) / "cutline" / "window.json"
SCHEMES = {
    "light": Adw.ColorScheme.FORCE_LIGHT,
    "dark": Adw.ColorScheme.FORCE_DARK,
    "system": Adw.ColorScheme.DEFAULT,
}


class Cutline(Adw.Application):
    __gtype_name__ = "CutlineApplication"

    def __init__(self):
        super().__init__(application_id=APP_ID)
        self.core = None
        self.window = None
        self.view = None
        self.failed = False
        try:
            self.state = json.loads(STATE.read_text())
            if not isinstance(self.state, dict):
                self.state = {}
        except (OSError, ValueError):
            self.state = {}

    def do_activate(self):
        if self.window:
            self.window.present()
            return
        self.set_accels_for_action("window.close", ["<Control>w", "<Control>q"])
        self.apply_theme()
        self.window = Adw.ApplicationWindow(application=self, title="Cutline", icon_name=APP_ID)
        self.window.set_size_request(820, 590)
        self.window.set_default_size(self.state.get("width", 1440), self.state.get("height", 910))
        if self.state.get("maximized"):
            self.window.maximize()
        self.window.set_content(Gtk.Spinner(spinning=True, halign=Gtk.Align.CENTER, valign=Gtk.Align.CENTER))
        self.window.present()
        self.window.connect("close-request", self.save_state)
        launcher = Gio.SubprocessLauncher.new(Gio.SubprocessFlags.STDIN_PIPE | Gio.SubprocessFlags.STDOUT_PIPE)
        launcher.setenv("CUTLINE_DATA", str(DATA), True)
        launcher.setenv("FILMCRAFT_CLI", str(ROOT / "filmcraft-cli"), True)
        try:
            self.core = launcher.spawnv([str(ROOT / "cutline-core"), "--desktop"])
            self.core.wait_async(None, self.core_exited)
            output = Gio.DataInputStream.new(self.core.get_stdout_pipe())
            output.read_line_async(GLib.PRIORITY_DEFAULT, None, self.ready)
        except GLib.Error as error:
            self.problem("Cutline 无法启动", error.message, fatal=True)

    def ready(self, stream, result):
        line, _ = stream.read_line_finish_utf8(result)
        if not line or not re.fullmatch(r"Cutline: http://127\.0\.0\.1:\d{1,5}", line):
            self.problem("无法打开工作区", "请检查本地项目目录是否可用，或是否已由其他进程打开。", fatal=True)
            return
        self.origin = line.split()[-1]
        session = WebKit.NetworkSession.new_ephemeral()
        session.set_proxy_settings(WebKit.NetworkProxyMode.NO_PROXY, None)
        session.connect("download-started", self.download)
        view = self.view = WebKit.WebView(network_session=session)
        view.get_settings().set_media_playback_requires_user_gesture(False)
        view.get_settings().set_enable_fullscreen(True)
        view.connect("notify::title", lambda v, _: self.window.set_title(v.get_title() or "Cutline"))
        view.connect("decide-policy", self.policy)
        view.connect("web-process-terminated", lambda *_: self.problem("工作区已中断", "请重新打开 Cutline。", fatal=True))

        # Keep GNOME's own window buttons on the same row as the workspace toolbar.
        overlay = Gtk.Overlay(child=view)
        controls = Gtk.WindowControls(side=Gtk.PackType.END)
        handle = Gtk.WindowHandle(child=controls, valign=Gtk.Align.START, halign=Gtk.Align.END,
                                  height_request=56, margin_end=10)
        overlay.add_overlay(handle)
        self.window.set_content(overlay)
        view.connect("enter-fullscreen", lambda *_: handle.set_visible(False))
        view.connect("leave-fullscreen", lambda *_: handle.set_visible(True))
        inset = controls.measure(Gtk.Orientation.HORIZONTAL, -1).natural + 24
        manager = view.get_user_content_manager()
        manager.register_script_message_handler("cutline", None)
        manager.connect("script-message-received::cutline", self.message)
        script = (ROOT / "window.js").read_text()
        args = json.dumps({"origin": self.origin, "inset": inset, "prefs": self.state.get("prefs", {})})
        manager.add_script(WebKit.UserScript.new(
            f"({script})({args})", WebKit.UserContentInjectedFrames.TOP_FRAME,
            WebKit.UserScriptInjectionTime.START, None, None,
        ))
        project = self.state.get("project", "")
        query = f"?project={project}" if re.fullmatch(r"[0-9a-f-]{36}", project) else ""
        view.load_uri(f"{self.origin}/{query}")
        view.grab_focus()

    def policy(self, view, decision, kind):
        if kind == WebKit.PolicyDecisionType.NEW_WINDOW_ACTION:
            decision.ignore()
            return True
        if kind == WebKit.PolicyDecisionType.NAVIGATION_ACTION:
            url = decision.get_navigation_action().get_request().get_uri()
            if not url.startswith(self.origin + "/"):
                decision.ignore()
                return True
            if url.endswith("?download=true"):
                decision.download()
                return True
        return False

    def download(self, session, item):
        def choose(download, name):
            dialog = Gtk.FileDialog(title="导出文件", initial_name=Path(name).name)
            dialog.save(self.window, None, destination)
            return True

        def destination(dialog, result):
            try:
                path = dialog.save_finish(result).get_path()
            except GLib.Error:
                item.cancel()
                return
            if not path:
                item.cancel()
                self.problem("无法导出", "请选择本地文件夹。")
                return
            item.set_allow_overwrite(True)
            item.set_destination(path)

        def failed(download, error):
            if error.code != WebKit.DownloadError.CANCELLED_BY_USER:
                self.problem("导出失败", error.message)

        item.connect("decide-destination", choose)
        item.connect("failed", failed)

    def message(self, manager, value):
        if not (self.view.get_uri() or "").startswith(self.origin + "/"):
            return
        action = value.to_string()
        if action == "maximize":
            if self.window.is_maximized():
                self.window.unmaximize()
            else:
                self.window.maximize()
        elif action == "move":
            surface = self.window.get_surface()
            pointer = self.window.get_display().get_default_seat().get_pointer()
            _, x, y, mask = surface.get_device_position(pointer)
            if mask & Gdk.ModifierType.BUTTON1_MASK:
                surface.begin_move(pointer, 1, x, y, Gdk.CURRENT_TIME)
        elif action.startswith("prefs:"):
            prefs = json.loads(action[6:])
            self.state["prefs"] = prefs
            self.apply_theme()

    def apply_theme(self):
        theme = self.state.get("prefs", {}).get("cutline-appearance")
        self.get_style_manager().set_color_scheme(SCHEMES.get(theme, Adw.ColorScheme.DEFAULT))

    def save_state(self, window):
        self.state["width"], self.state["height"] = window.get_default_size()
        self.state["maximized"] = window.is_maximized()
        if self.view:
            match = re.search(r"\bproject=([0-9a-f-]{36})", self.view.get_uri() or "")
            if match:
                self.state["project"] = match[1]
        STATE.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        GLib.file_set_contents(str(STATE), json.dumps(self.state).encode())
        return False

    def problem(self, title, reason, fatal=False):
        if self.failed:
            return
        self.failed = fatal
        dialog = Adw.AlertDialog.new(title, reason)
        dialog.add_response("close", "关闭")
        if fatal:
            dialog.connect("response", lambda *_: self.quit())
        dialog.present(self.window)

    def core_exited(self, child, result):
        child.wait_finish(result)
        self.core = None
        self.problem("剪辑服务已退出", "请重新打开 Cutline。", fatal=True)

    def do_shutdown(self):
        if self.core:
            self.core.get_stdin_pipe().close()
        Adw.Application.do_shutdown(self)


if __name__ == "__main__":
    GLib.set_prgname(APP_ID)
    GLib.set_application_name("Cutline")
    sys.exit(Cutline().run(sys.argv))
