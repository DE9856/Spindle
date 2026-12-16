# Drives the installed spindle_menu.py with the real Nautilus GI bindings and fake file
# objects. Prints one JSON object: scenario -> menu tree ([label, [sub labels], [sub tree]]).
# `click PATH DIR|FILE "A>B>C" OUTPUT`: activates that item for PATH, exits once OUTPUT exists.
import importlib.util
import json
import os
import sys
import time

ext_path, mode = sys.argv[1], sys.argv[2]
spec = importlib.util.spec_from_file_location("spindle_menu", ext_path)
menu = importlib.util.module_from_spec(spec)
spec.loader.exec_module(menu)


class Loc:
    def __init__(self, path):
        self.path = path

    def get_path(self):
        return self.path


class File:
    def __init__(self, path, mime, scheme="file", directory=False):
        self.path, self.mime, self.scheme, self.directory = path, mime, scheme, directory

    def get_uri_scheme(self):
        return self.scheme

    def get_location(self):
        return Loc(self.path)

    def get_mime_type(self):
        return self.mime

    def is_directory(self):
        return self.directory


def tree(items):
    out = []
    for it in items:
        sub = it.props.menu
        kids = sub.get_items() if sub else None
        out.append([it.props.label, [s.props.label for s in kids] if sub else None, tree(kids) if sub else None])
    return out


provider = menu.SpindleMenu()
if mode == "list":
    d = "/tmp/x"
    cases = {
        "png": [File(d + "/a.png", "image/png")],
        "png+jpg": [File(d + "/a.png", "image/png"), File(d + "/b.jpg", "image/jpeg")],
        "png+mp3": [File(d + "/a.png", "image/png"), File(d + "/b.mp3", "audio/mpeg")],
        "alias-bmp": [File(d + "/a.bmp", "image/x-ms-bmp")],
        "zip": [File(d + "/sample.zip", "application/zip")],
        "targz": [File(d + "/photos.tar.gz", "application/x-compressed-tar")],
        "two-zips": [File(d + "/a.zip", "application/zip"), File(d + "/b.7z", "application/x-7z-compressed")],
        "folder": [File(d + "/Pictures", "inode/directory", directory=True)],
        "two-folders": [File(d + "/A", "inode/directory", directory=True), File(d + "/B", "inode/directory", directory=True)],
        "folder+file": [File(d + "/A", "inode/directory", directory=True), File(d + "/a.png", "image/png")],
        "sftp": [File(None, "image/png", scheme="sftp")],
        "unknown": [File(d + "/a.xyz", "application/octet-stream")],
        "csv": [File(d + "/data.csv", "text/csv")],
        "csv-alias": [File(d + "/data.CSV", "text/x-comma-separated-values")],
        "md": [File(d + "/README.md", "text/markdown")],
        "txt": [File(d + "/notes.txt", "text/plain")],
        "log": [File(d + "/app.log", "text/plain")],
        "xlsx": [File(d + "/book.xlsx", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")],
        "xls-alias": [File(d + "/old.xls", "application/x-msexcel")],
        "ods": [File(d + "/book.ods", "application/vnd.oasis.opendocument.spreadsheet")],
        "xlsx+ods": [
            File(d + "/a.xlsx", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
            File(d + "/b.ods", "application/vnd.oasis.opendocument.spreadsheet"),
        ],
        "md+txt": [File(d + "/a.md", "text/markdown"), File(d + "/b.txt", "text/plain")],
    }
    print(json.dumps({k: tree(provider.get_file_items(v)) for k, v in cases.items()}))
else:
    target, kind, labels, out = sys.argv[3], sys.argv[4], sys.argv[5].split(">"), sys.argv[6]
    is_dir = kind == "DIR"
    items = provider.get_file_items([File(target, "inode/directory" if is_dir else "image/png", directory=is_dir)])
    for label in labels:
        it = next(i for i in items if i.props.label == label)
        items = it.props.menu.get_items() if it.props.menu else None
    it.activate()
    deadline = time.time() + 20
    while not os.path.exists(out):
        if time.time() > deadline:
            sys.exit("no output from the menu click")
        time.sleep(0.05)
    print(json.dumps({"output": out}))
