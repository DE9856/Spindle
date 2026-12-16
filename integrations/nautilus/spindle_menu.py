# Spindle for GNOME Files (nautilus-python 4). Installed by `spindle menu install`.
#
# No conversion logic here: the menu comes from a cached `spindle targets --dump` (refreshed
# when the spindle binary changes), and every item runs `spindle enqueue ...` in the background.
# Nothing here opens user files: only names and the MIME types Nautilus already knows.
# Hidden for non-local locations (MTP, sftp, smb, trash, recent).

import json
import os
import subprocess
import threading

import gi

gi.require_version("Nautilus", "4.1")
from gi.repository import GObject, Nautilus  # noqa: E402

# Replaced by `spindle menu install`; SPINDLE_EXE overrides it (tests).
SPINDLE = os.environ.get("SPINDLE_EXE", "@SPINDLE_EXE@")


def _cache_path():
    base = os.environ.get("XDG_CACHE_HOME") or os.path.join(os.path.expanduser("~"), ".cache")
    return os.path.join(base, "spindle", "menu-targets.json")


def _stamp():
    """Size + mtime of the spindle binary: a new build or version refreshes the cache."""
    try:
        st = os.stat(SPINDLE)
    except OSError:
        return None
    return [st.st_size, st.st_mtime_ns]


def _mtime(path):
    try:
        return os.stat(path).st_mtime_ns
    except OSError:
        return None


class _Targets:
    """The cached dump, reloaded when the binary changed or the helper rewrote the cache
    (LibreOffice installed or removed: `menu::refresh`)."""

    def __init__(self):
        self.stamp = None
        self.mtime = None
        self.dump = None

    def get(self):
        stamp = _stamp()
        if stamp is None:
            return None
        path = _cache_path()
        mtime = _mtime(path)
        if self.dump is not None and self.stamp == stamp and self.mtime == mtime:
            return self.dump
        try:
            with open(path, encoding="utf-8") as f:
                cached = json.load(f)
            if cached.get("stamp") == stamp:
                self.stamp, self.mtime, self.dump = stamp, mtime, cached["dump"]
                return self.dump
        except (OSError, ValueError, KeyError):
            pass
        # Once per new binary: ask it (~20 ms; doesn't start the helper).
        try:
            out = subprocess.run(
                [SPINDLE, "targets", "--dump"],
                stdin=subprocess.DEVNULL,
                capture_output=True,
                timeout=5,
                check=True,
            ).stdout
            dump = json.loads(out)
        except (OSError, ValueError, subprocess.SubprocessError):
            return None
        try:
            os.makedirs(os.path.dirname(path), exist_ok=True)
            tmp = path + ".tmp"
            with open(tmp, "w", encoding="utf-8") as f:
                json.dump({"stamp": stamp, "dump": dump}, f)
            os.replace(tmp, path)
        except OSError:
            pass
        self.stamp, self.mtime, self.dump = stamp, _mtime(path), dump
        return dump


def _run(args):
    """Start `spindle <args>` without blocking Nautilus; a thread reaps it."""

    def wait():
        try:
            subprocess.run(
                [SPINDLE, *args],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
            )
        except OSError:
            pass

    threading.Thread(target=wait, daemon=True).start()


def _label(ext):
    return ext.upper()


def _ext(path):
    name = os.path.basename(path)
    return name.rpartition(".")[2].lower() if "." in name else ""


def _archive_stem(name):
    """`photos.tar.gz` -> `photos`, `a.zip` -> `a` (same rule as spindle's output_stem)."""
    stem, dot, ext = name.rpartition(".")
    if not dot or not stem:
        return name
    if ext.lower() in ("gz", "bz2", "xz", "zst", "lz", "lzma", "z") and stem.lower().endswith(".tar"):
        stem = stem[:-4]
    return stem


def build_items(dump, files, run=_run):
    """Menu items for `files` (Nautilus.FileInfo-like objects). Pure; tests call it directly."""
    if not files or any(f.get_uri_scheme() != "file" for f in files):
        return []
    paths = [f.get_location().get_path() for f in files]
    if any(p is None for p in paths):
        return []
    aliases = dump.get("aliases", {})
    dirs = [f.is_directory() for f in files]
    mimes = [aliases.get(f.get_mime_type(), f.get_mime_type()) for f in files]
    items = []

    def item(name, label, args):
        it = Nautilus.MenuItem(name="Spindle::" + name, label=label)
        it.connect("activate", lambda _it: run(args + paths))
        return it

    def submenu(name, label, entries):
        top = Nautilus.MenuItem(name="Spindle::" + name, label=label)
        menu = Nautilus.Menu()
        for e in entries:
            menu.append_item(e)
        top.set_submenu(menu)
        return top

    # Convert to > : targets every selected file can take (order of the first file's list).
    # Text MIME types count only with the extension detection trusts (`a.log` is text/plain too).
    by_name = dump.get("by_name", {})
    if not any(dirs):
        lists = []
        for m, p in zip(mimes, paths):
            names = by_name.get(m)
            if names is not None and _ext(p) not in names:
                lists.append([])
                continue
            t = list(dump.get("convert", {}).get(m, []))
            t += [x for x in dump.get("animated", {}).get(m, []) if x not in t]
            lists.append(t)
        common = [t for t in lists[0] if all(t in other for other in lists[1:])]
        if common:
            entries = [item("convert-" + t, _label(t), ["enqueue", "--to", t]) for t in common]
            items.append(submenu("convert", "Convert to", entries))

    # Extract: every selected file is an archive Spindle can read.
    extractable = set(dump.get("extract", []))
    if not any(dirs) and all(m in extractable for m in mimes):
        items.append(item("extract-here", "Extract here", ["enqueue", "--extract"]))
        if len(paths) == 1:
            folder = _archive_stem(os.path.basename(paths[0]))
            label = "Extract to “%s/”" % folder
        else:
            label = "Extract each to its own folder"
        items.append(item("extract-folder", label, ["enqueue", "--extract", "--folder"]))

    # Convert contents > All images to > JPG ... : folders only (the helper lists them).
    contents = dump.get("contents", {})
    if all(dirs):
        groups = []
        for kind, label in (("image", "All images to"), ("video", "All videos to"), ("audio", "All audio to")):
            targets = contents.get(kind, [])
            if targets:
                entries = [
                    item("contents-%s-%s" % (kind, t), _label(t), ["enqueue", "--contents", kind, "--to", t])
                    for t in targets
                ]
                groups.append(submenu("contents-" + kind, label, entries))
        if groups:
            items.append(submenu("contents", "Convert contents", groups))

    # Compress to > : any selection of files and folders, one archive.
    kinds = dump.get("compress", [])
    if kinds:
        entries = [item("compress-" + k, _label(k), ["enqueue", "--compress", k]) for k in kinds]
        items.append(submenu("compress", "Compress to", entries))
    return items


class SpindleMenu(GObject.GObject, Nautilus.MenuProvider):
    def __init__(self):
        super().__init__()
        self.targets = _Targets()

    def get_file_items(self, files):
        dump = self.targets.get()
        if dump is None:
            return []
        return build_items(dump, files)
