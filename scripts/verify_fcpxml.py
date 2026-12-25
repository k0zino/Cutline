#!/usr/bin/env python3
"""Independent, read-only verifier for Cutline FCPXML 1.10 handoff files.

Checks (in this order):
  1. XML well-formedness with the standard library ElementTree after rejecting
     external SYSTEM/PUBLIC DOCTYPE or ENTITY declarations before parsing.
  2. Resource IDs, every ref/format IDREF, lane values, unused/duplicate resources.
  3. FCPXML 1.10 hierarchy, format/sequence parameters and the T01 spine layout.
  4. media-rep file:// URIs: local existence and URL-encoding/escaping problems
     (unencoded spaces/non-ASCII/percent/hash delimiters are hard errors).
     Only local filesystem metadata is checked; no network access is attempted.
  5. Optional reference comparison with tests/fixtures/handoff/v1/expected.json at 25 fps.
     Connected-clip offsets are interpreted in the parent clip's local timeline,
     as documented by the Apple DTD, and inferred absolute start = parent start + offset.
  6. Independent Apple DTD validation with `xmllint --nonet --noout --dtdvalid`.

The tool never modifies the input FCPXML and does not implement exporter fixes.
--report writes via a sibling temp file + os.replace and refuses any target that
resolves to the input inode/path (same path, hard link, symlink, case alias).

Exit codes:
  0  all checks pass and reference expectations match
  1  hard validation error (syntax/security/structure/ref/URI, missing or failed DTD/xmllint)
  2  usage/configuration error (missing input, missing expected fixture, conflicting report path)
  3  hard checks pass, but reference comparison still has timeline findings
"""

from __future__ import annotations

import argparse
from collections import Counter, defaultdict
from fractions import Fraction
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import string
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET
from urllib.parse import unquote, urlsplit

TOOL_VERSION = "1.1"
TARGET_VERSION = "1.10"
DEFAULT_FPS = Fraction(25, 1)
DEFAULT_WIDTH = 1920
DEFAULT_HEIGHT = 1080
DEFAULT_SEQUENCE_FRAMES = 1875

REPO_ROOT = Path(__file__).resolve().parents[1]
DEFAULT_EXPECTED = REPO_ROOT / "tests/fixtures/handoff/v1/expected.json"

FCP_DTD_RELATIVE = (
    "Contents/Frameworks/Interchange.framework/Versions/A/Resources/FCPXMLv1_10.dtd"
)
FCP_APPS = (
    "Final Cut Pro Creator Studio.app",
    "Final Cut Pro.app",
    "Final Cut Pro Trial.app",
)

TIME_RE = re.compile(r"^([+-]?)(\d+(?:\.\d+)?)(?:/(\d+))?s$")
INT_RE = re.compile(r"^[+-]?\d+$")
DB_RE = re.compile(r"^([+-]?\d+(?:\.\d+)?)dB$")
HEX_DIGITS = set(string.hexdigits)


class ConfigError(Exception):
    """Bad CLI/configuration input (exit 2), not an FCPXML verification result."""


# ---------------------------------------------------------------------------
# Small utilities


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def report_target_conflict(input_path: Path, report_path: Path):
    """Return a reason string when --report would address the input file itself.

    Covers the same path, relative/absolute normalisation, symlinks, hard links,
    case-insensitive filesystem aliases (via samefile on existing targets) and
    existing directories. Must be called again after creating parent directories
    and immediately before the atomic replace.
    """
    try:
        input_real = os.path.realpath(os.fspath(input_path))
        report_real = os.path.realpath(os.fspath(report_path))
    except OSError:
        input_real = os.path.abspath(os.fspath(input_path))
        report_real = os.path.abspath(os.fspath(report_path))
    if report_real == input_real:
        return f"resolves to the input path {input_real}"
    if os.path.lexists(os.fspath(report_path)):
        try:
            if os.path.samefile(input_path, report_path):
                return "is the same file/inode as the input (hard link, symlink, or case alias)"
        except OSError:
            pass
        if os.path.isdir(report_path):
            return "is an existing directory, not a report file"
    return None


def write_report_atomically(report_path: Path, content: str, input_path: Path, input_sha256):
    """Write a report via a sibling temp file + os.replace, never touching the input."""
    report_path = Path(report_path)
    conflict = report_target_conflict(input_path, report_path)
    if conflict:
        raise ConfigError(f"--report path conflicts with input FCPXML: {report_path} {conflict}")
    parent = report_path.parent
    try:
        parent.mkdir(parents=True, exist_ok=True)
    except OSError as exc:
        raise ConfigError(f"cannot create report directory {parent}: {exc}")
    conflict = report_target_conflict(input_path, report_path)
    if conflict:
        raise ConfigError(f"--report path conflicts with input FCPXML: {report_path} {conflict}")
    if os.path.isdir(os.fspath(report_path)):
        raise ConfigError(f"--report path is an existing directory, not a report file: {report_path}")
    temp_path = None
    try:
        fd, temp_name = tempfile.mkstemp(prefix=".cutline-report-", dir=str(parent))
        temp_path = Path(temp_name)
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(content)
        conflict = report_target_conflict(input_path, report_path)
        if conflict:
            raise ConfigError(f"--report path conflicts with input FCPXML: {report_path} {conflict}")
        os.replace(str(temp_path), str(report_path))
        temp_path = None
    except OSError as exc:
        raise ConfigError(f"cannot write report {report_path}: {exc}")
    finally:
        if temp_path is not None:
            try:
                temp_path.unlink()
            except OSError:
                pass
    if input_sha256 is not None:
        try:
            after_hash = sha256_file(input_path)
        except OSError as exc:
            raise ConfigError(f"cannot re-read input after writing report {report_path}: {exc}")
        if after_hash != input_sha256:
            raise ConfigError(
                f"input FCPXML hash changed while writing report {report_path}; "
                "input must remain unchanged"
            )


def frac_json(value):
    """Fraction/int -> JSON-safe int when integral, otherwise float."""
    if value is None:
        return None
    if isinstance(value, Fraction):
        if value.denominator == 1:
            return value.numerator
        return float(value)
    return value


def to_jsonable(value):
    """Convert Fractions/sets/tuples/Paths and drop internal `_` keys."""
    if isinstance(value, Fraction):
        return frac_json(value)
    if isinstance(value, Path):
        return str(value)
    if isinstance(value, dict):
        return {str(k): to_jsonable(v) for k, v in value.items() if not str(k).startswith("_")}
    if isinstance(value, (list, tuple)):
        return [to_jsonable(v) for v in value]
    if isinstance(value, (set, frozenset)):
        return sorted(to_jsonable(v) for v in value)
    return value


def direct_children(elem, tag):
    return [child for child in list(elem) if child.tag == tag]


def walk_tree(root):
    items = []

    def rec(elem, path, parent):
        items.append((elem, path, parent))
        for index, child in enumerate(list(elem)):
            rec(child, f"{path}/{child.tag}[{index}]", elem)

    rec(root, root.tag, None)
    return items


def common_dtd_paths():
    paths = []
    for base in (Path("/Applications"), Path.home() / "Applications"):
        for app in FCP_APPS:
            paths.append(base / app / FCP_DTD_RELATIVE)
    deduped = []
    seen = set()
    for path in paths:
        key = str(path)
        if key not in seen:
            seen.add(key)
            deduped.append(path)
    return deduped


def decode_xml_for_scan(raw: bytes) -> str:
    """Decode XML bytes for the cheap pre-parse external-reference scan."""
    if raw.startswith(b"\xff\xfe") or raw.startswith(b"\xfe\xff"):
        return raw.decode("utf-16", errors="replace")
    if raw.startswith(b"\xef\xbb\xbf"):
        raw = raw[3:]
    if raw.startswith(b"<\x00"):
        return raw.decode("utf-16-le", errors="replace")
    if raw.startswith(b"\x00<"):
        return raw.decode("utf-16-be", errors="replace")
    match = re.match(
        br"\s*<\?xml[^>]*?encoding\s*=\s*['\"]([A-Za-z0-9._-]+)['\"]", raw[:512], re.I
    )
    encoding = match.group(1).decode("ascii", "ignore") if match else "utf-8"
    try:
        return raw.decode(encoding, errors="replace")
    except (LookupError, UnicodeDecodeError):
        return raw.decode("utf-8", errors="replace")


def mask_xml_non_markup(text: str) -> str:
    """Blank comments, CDATA and PIs so keyword scanning ignores their contents."""
    blank = lambda match: " " * len(match.group(0))
    text = re.sub(r"<!--.*?-->", blank, text, flags=re.S)
    text = re.sub(r"<!\[CDATA\[.*?\]\]>", blank, text, flags=re.S)
    text = re.sub(r"<\?.*?\?>", blank, text, flags=re.S)
    return text


def extract_markup_declaration(text: str, start: int):
    """Extract a <!...> declaration, respecting quotes and [...] internal subsets."""
    quote = None
    bracket_depth = 0
    index = start
    while index < len(text):
        char = text[index]
        if quote is not None:
            if char == quote:
                quote = None
        else:
            if char in "\"'":
                quote = char
            elif char == "[":
                bracket_depth += 1
            elif char == "]" and bracket_depth > 0:
                bracket_depth -= 1
            elif char == ">" and bracket_depth == 0:
                return text[start:index + 1], index + 1
        index += 1
    return text[start:], len(text)


def scan_external_xml_references(raw: bytes) -> list:
    """Detect external SYSTEM/PUBLIC DOCTYPE or ENTITY declarations before parsing.

    Normal `<!DOCTYPE fcpxml>` (used by Cutline) has no SYSTEM/PUBLIC and is allowed.
    Quoted strings are blanked for keyword matching so ordinary attribute/content text
    containing the word SYSTEM is not misclassified.
    """
    text = mask_xml_non_markup(decode_xml_for_scan(raw))
    violations = []
    for match in re.finditer(r"<!(DOCTYPE|ENTITY)\b", text, re.I):
        kind = match.group(1).upper()
        declaration, _end = extract_markup_declaration(text, match.start())
        candidate = declaration
        if kind == "DOCTYPE":
            # Check only the external identifier before a possible internal subset;
            # ENTITY declarations inside the subset are visited separately.
            candidate = declaration.split("[", 1)[0]
        without_quotes = re.sub(
            r'"[^"]*"|\'[^\']*\'', lambda m: " " * len(m.group(0)), candidate
        )
        if re.search(r"\b(?:SYSTEM|PUBLIC)\b", without_quotes, re.I):
            snippet = re.sub(r"\s+", " ", declaration).strip()
            if len(snippet) > 180:
                snippet = snippet[:177] + "..."
            violations.append(f"external {kind} declaration: {snippet}")
    return violations


# ---------------------------------------------------------------------------
# Time handling (exact rational seconds, T01 has 25 fps)


def parse_time_seconds(value: str) -> Fraction:
    if value is None:
        raise ValueError("missing time value")
    text = str(value).strip()
    match = TIME_RE.match(text)
    if not match:
        raise ValueError(f"invalid FCPXML time {value!r} (expected rational/integer seconds ending in 's')")
    sign = -1 if match.group(1) == "-" else 1
    numerator = Fraction(match.group(2))
    denominator = int(match.group(3)) if match.group(3) else 1
    if denominator == 0:
        raise ValueError(f"zero denominator in time {value!r}")
    return sign * numerator / denominator


def make_time_info(raw: str, fps: Fraction):
    seconds = parse_time_seconds(raw)
    frames = seconds * fps
    return {
        "raw": raw,
        "seconds": frac_json(seconds),
        "frames": frac_json(frames),
        "timecode": format_timecode(frames, fps),
        "_seconds": seconds,
        "_frames": frames,
    }


def format_timecode(frames, fps: Fraction):
    if frames is None:
        return None
    fr = frames if isinstance(frames, Fraction) else Fraction(frames)
    if fps.denominator != 1:
        return f"{frac_json(fr)}f@{fps.numerator}/{fps.denominator}fps"
    if fr.denominator != 1:
        return f"non-integer frame ({float(fr):.3f})"
    nominal = fps.numerator
    if nominal <= 0:
        return f"{fr.numerator}f"
    n = fr.numerator
    sign = "-" if n < 0 else ""
    n = abs(n)
    ff = n % nominal
    total_seconds = n // nominal
    ss = total_seconds % 60
    mm = (total_seconds // 60) % 60
    hh = total_seconds // 3600
    return f"{sign}{hh:02d}:{mm:02d}:{ss:02d}:{ff:02d}"


def delta_text(delta_frames: Fraction, fps: Fraction):
    if delta_frames == 0:
        return "0f (0s)"
    sign = "+" if delta_frames > 0 else "-"
    magnitude = abs(delta_frames)
    seconds = magnitude / fps
    return f"{sign}{frac_json(magnitude)}f ({sign}{float(seconds):g}s)"


def parse_int_attr(raw):
    if raw is None or not INT_RE.match(str(raw).strip()):
        return None
    return int(str(raw).strip())


def parse_db_volume(elem):
    """Return (db, raw, error) from a direct child <adjust-volume amount=...>."""
    vol = elem.find("adjust-volume")
    if vol is None:
        return None, None, None
    raw = vol.attrib.get("amount")
    if raw is None:
        return None, None, "adjust-volume missing amount"
    match = DB_RE.match(raw.strip())
    if not match:
        return None, raw, f"invalid adjust-volume amount {raw!r}"
    return float(match.group(1)), raw, None


# ---------------------------------------------------------------------------
# file:// URI inspection (local only, never network)


def inspect_file_uri(src: str) -> dict:
    issues = []

    def add(severity, code, detail):
        issues.append({"severity": severity, "code": code, "detail": detail})

    result = {
        "src": src,
        "scheme": None,
        "netloc": None,
        "raw_path": None,
        "decoded_path": None,
        "filename": None,
        "exists": None,
        "is_file": None,
        "ok": False,
        "has_warnings": False,
        "issues": issues,
    }
    if not isinstance(src, str) or not src:
        add("error", "empty_src", "media-rep src is missing or empty")
        return result
    try:
        parsed = urlsplit(src)
    except ValueError as exc:
        add("error", "invalid_uri", f"URI cannot be parsed: {exc}")
        return result

    result.update(scheme=parsed.scheme, netloc=parsed.netloc, raw_path=parsed.path)
    if parsed.scheme.lower() != "file":
        add(
            "error",
            "not_file_uri",
            f"URI scheme {parsed.scheme!r} is not local file://; no network access is attempted",
        )
        return result
    if parsed.netloc.lower() not in ("", "localhost"):
        add(
            "error",
            "nonlocal_file_host",
            f"file URI host {parsed.netloc!r} is not empty/localhost; no network access is attempted",
        )
        return result

    raw_path = parsed.path
    if "#" in src:
        add(
            "error",
            "raw_hash_delimiter",
            "raw '#' is parsed as a URI fragment; encode '#' in filenames as %23",
        )
    if "?" in src:
        add(
            "error",
            "raw_query_delimiter",
            "raw '?' is parsed as a URI query; encode '?' in filenames as %3F",
        )
    if parsed.query:
        add("error", "unexpected_query", f"file URI contains query component {parsed.query!r}")
    if parsed.fragment:
        add("error", "unexpected_fragment", f"file URI contains fragment component {parsed.fragment!r}")
    if "\\" in raw_path:
        add("error", "raw_backslash", "backslash is not valid in a URI path; use '/' or percent-encoding")

    if any(ch == " " or ch.isspace() for ch in raw_path):
        add("error", "unescaped_space", "whitespace in URI path is not percent-encoded")
    if any(ord(ch) > 127 for ch in raw_path):
        add(
            "error",
            "unescaped_non_ascii",
            "non-ASCII character in URI path is not percent-encoded (encode UTF-8 bytes as %HH)",
        )

    malformed = []
    other_unescaped = []
    percent_count = 0
    safe_extra = set("-._~!$&'()*+,;=:@/")
    i = 0
    while i < len(raw_path):
        ch = raw_path[i]
        if ch == "%":
            if i + 2 < len(raw_path) and raw_path[i + 1] in HEX_DIGITS and raw_path[i + 2] in HEX_DIGITS:
                percent_count += 1
                i += 3
                continue
            malformed.append(f"offset {i}: {raw_path[i:i + 3]!r}")
            i += 1
            continue
        if ch.isascii() and (ch.isalnum() or ch in safe_extra):
            i += 1
            continue
        if not (ch == " " or ord(ch) > 127):
            other_unescaped.append(ch)
        i += 1
    if malformed:
        add("error", "malformed_percent_escape", "malformed percent escape(s): " + "; ".join(malformed))
    if other_unescaped:
        chars = "".join(sorted(set(other_unescaped)))
        add("error", "unescaped_uri_character", f"raw character(s) not allowed unescaped in URI path: {chars!r}")

    try:
        decoded = unquote(raw_path, encoding="utf-8", errors="strict")
    except UnicodeDecodeError as exc:
        add("error", "invalid_percent_utf8", f"percent-encoded bytes are not valid UTF-8: {exc}")
        decoded = unquote(raw_path, encoding="utf-8", errors="replace")

    if os.name == "nt":
        if re.match(r"^/[A-Za-z]:", decoded):
            decoded = decoded[1:]
        decoded = decoded.replace("/", os.sep)
    result["decoded_path"] = decoded
    result["filename"] = Path(decoded).name if decoded else None
    result["percent_escapes"] = percent_count

    absolute = decoded.startswith("/") or (os.name == "nt" and re.match(r"^[A-Za-z]:[\\/]", decoded) is not None)
    if not decoded or not absolute:
        add("error", "file_uri_not_absolute", f"decoded file URI path is not absolute: {decoded!r}")
    else:
        path = Path(decoded)
        try:
            exists = path.exists()
            is_file = path.is_file()
        except OSError as exc:
            exists = False
            is_file = False
            add("error", "local_path_error", f"cannot stat decoded path: {exc}")
        result["exists"] = exists
        result["is_file"] = is_file
        if not exists:
            add("error", "local_path_missing", f"decoded local path does not exist: {decoded}")
        elif not is_file:
            add("error", "local_path_not_file", f"decoded local path is not a regular file: {decoded}")

    result["ok"] = not any(issue["severity"] == "error" for issue in issues)
    result["has_warnings"] = any(issue["severity"] == "warning" for issue in issues)
    return result


# ---------------------------------------------------------------------------
# Resource / ID / ref / lane checks


def analyze_resources(root, walk):
    errors = []
    warnings = []
    observations = []
    walk_by_elem = {id(elem): (path, parent) for elem, path, parent in walk}

    # All id attributes, including text-style-def and project IDs.
    id_locations = defaultdict(list)
    for elem, path, _parent in walk:
        raw = elem.attrib.get("id")
        if raw is not None:
            id_locations[raw].append({"tag": elem.tag, "path": path})
    duplicate_ids = []
    for raw, locations in sorted(id_locations.items()):
        if len(locations) > 1:
            duplicate_ids.append({"id": raw, "locations": locations})
    for item in duplicate_ids:
        errors.append(
            f"duplicate XML id attribute {item['id']!r} at "
            + ", ".join(f"{loc['tag']} ({loc['path']})" for loc in item["locations"])
        )

    resources_elements = direct_children(root, "resources")
    resource_records = []
    resource_by_id = {}
    resource_id_locations = defaultdict(list)
    if not resources_elements:
        errors.append("missing <resources> element under <fcpxml>")
    elif len(resources_elements) > 1:
        warnings.append(f"multiple <resources> elements found: {len(resources_elements)}")
    for resources_elem in resources_elements:
        for index, elem in enumerate(list(resources_elem)):
            path = f"{id_location_path(walk_by_elem, resources_elem, 'resources')}/{elem.tag}[{index}]"
            rid = elem.attrib.get("id")
            if rid is None:
                errors.append(f"resource <{elem.tag}> at {path} is missing required id")
            else:
                resource_id_locations[rid].append({"tag": elem.tag, "path": path})
            record = {
                "id": rid,
                "tag": elem.tag,
                "name": elem.attrib.get("name"),
                "path": path,
                "has_audio": elem.attrib.get("hasAudio"),
                "has_video": elem.attrib.get("hasVideo"),
                "used": False,
                "ref_count": 0,
                "media_srcs": [],
                "media_rep_count": 0,
                "_elem": elem,
            }
            resource_records.append(record)
            if rid is not None and rid not in resource_by_id:
                resource_by_id[rid] = record

    duplicate_resource_ids = []
    for rid, locations in sorted(resource_id_locations.items()):
        if len(locations) > 1:
            duplicate_resource_ids.append(
                {
                    "id": rid,
                    "locations": locations,
                }
            )
            errors.append(
                f"duplicate resource ID {rid!r}: "
                + ", ".join(f"<{loc['tag']}>" for loc in locations)
            )

    # Text style definitions are IDs too, but not resource-table entries.
    style_defs = {}
    style_def_duplicates = []
    for elem, path, _parent in walk:
        if elem.tag != "text-style-def":
            continue
        sid = elem.attrib.get("id")
        if sid is None:
            errors.append(f"<text-style-def> at {path} is missing id")
            continue
        if sid in style_defs:
            style_def_duplicates.append({"id": sid, "path": path})
        else:
            style_defs[sid] = {"id": sid, "path": path, "elem": elem}
    if style_def_duplicates:
        errors.append(
            "duplicate <text-style-def> id(s): "
            + ", ".join(f"{d['id']} ({d['path']})" for d in style_def_duplicates)
        )

    # Inspect every media-rep src (all under resources in Cutline output, but
    # the traversal also catches misplaced ones).
    media_refs = []
    handled_media_rep_ids = set()

    def inspect_media_rep(media_elem, resource_record, path):
        src = media_elem.attrib.get("src")
        uri = inspect_file_uri(src) if src is not None else inspect_file_uri("")
        entry = {
            "resource_id": resource_record["id"] if resource_record else None,
            "resource_name": resource_record["name"] if resource_record else None,
            "resource_tag": resource_record["tag"] if resource_record else None,
            "path": path,
        }
        entry.update(uri)
        entry["asset_name_matches_src_basename"] = bool(
            resource_record and resource_record["name"] and entry["filename"] == resource_record["name"]
        )
        media_refs.append(entry)
        if resource_record is not None:
            resource_record["media_rep_count"] += 1
            resource_record["media_srcs"].append(src)
            if resource_record["name"] and entry["filename"] and entry["filename"] != resource_record["name"]:
                observations.append(
                    f"asset {resource_record['id']} name={resource_record['name']!r} "
                    f"media-rep filename={entry['filename']!r} "
                    f"(local file exists={entry['exists']})"
                )
        for issue in uri["issues"]:
            if issue["severity"] == "error":
                errors.append(
                    f"media-rep {resource_record['id'] if resource_record else path}: "
                    f"[{issue['code']}] {issue['detail']}"
                )
            else:
                warnings.append(
                    f"media-rep {resource_record['id'] if resource_record else path}: "
                    f"[{issue['code']}] {issue['detail']}"
                )

    for record in resource_records:
        if record["tag"] != "asset":
            continue
        media_elems = direct_children(record["_elem"], "media-rep")
        if not media_elems:
            errors.append(f"asset resource {record['id']} has no <media-rep> child")
        for index, media_elem in enumerate(media_elems):
            if not media_elem.attrib.get("src"):
                errors.append(f"asset resource {record['id']} media-rep[{index}] has no src")
            inspect_media_rep(media_elem, record, f"{record['path']}/media-rep[{index}]")
            handled_media_rep_ids.add(id(media_elem))

    for elem, path, _parent in walk:
        if elem.tag == "media-rep" and id(elem) not in handled_media_rep_ids:
            inspect_media_rep(elem, None, path)

    # All IDREF attributes. `ref` on text-style points to a text-style-def;
    # normal resource refs and format refs point into <resources>.
    idref_attrs = ("ref", "format", "projectRef", "dataLocator", "tracking")
    ref_checks = []
    used_resource_ids = set()
    used_style_def_ids = set()
    for elem, path, _parent in walk:
        for attr in idref_attrs:
            if attr not in elem.attrib:
                continue
            raw = elem.attrib[attr]
            check = {
                "element": elem.tag,
                "path": path,
                "attr": attr,
                "value": raw,
                "target_kind": None,
                "target_tag": None,
                "ok": False,
                "error": None,
            }
            if attr == "ref" and elem.tag == "text-style":
                check["target_kind"] = "text-style-def"
                target = style_defs.get(raw)
                if target is not None:
                    check["ok"] = True
                    check["target_tag"] = "text-style-def"
                    used_style_def_ids.add(raw)
                else:
                    if raw in id_locations:
                        check["error"] = (
                            f"text-style ref {raw!r} resolves to non-text-style-def ID "
                            f"<{id_locations[raw][0]['tag']}>"
                        )
                    else:
                        check["error"] = f"dangling text-style ref {raw!r}: no matching <text-style-def id>"
            elif attr == "ref":
                check["target_kind"] = "resource"
                target = resource_by_id.get(raw)
                if target is not None:
                    check["ok"] = True
                    check["target_tag"] = target["tag"]
                    target["used"] = True
                    target["ref_count"] += 1
                    used_resource_ids.add(raw)
                else:
                    if raw in id_locations:
                        check["error"] = (
                            f"ref {raw!r} resolves to non-resource ID "
                            f"<{id_locations[raw][0]['tag']}> instead of <resources>"
                        )
                    else:
                        check["error"] = f"dangling ref {raw!r}: no resource with that id"
            elif attr == "format":
                check["target_kind"] = "format-resource"
                target = resource_by_id.get(raw)
                if target is None:
                    check["error"] = f"dangling format ref {raw!r}: no format resource with that id"
                elif target["tag"] != "format":
                    check["error"] = f"format ref {raw!r} resolves to <{target['tag']}> instead of <format>"
                else:
                    check["ok"] = True
                    check["target_tag"] = "format"
                    target["used"] = True
                    target["ref_count"] += 1
                    used_resource_ids.add(raw)
            else:
                check["target_kind"] = "any-id"
                tags = id_locations.get(raw)
                if tags:
                    check["ok"] = True
                    check["target_tag"] = tags[0]["tag"]
                else:
                    check["error"] = f"dangling {attr} reference {raw!r}"
            ref_checks.append(check)
            if not check["ok"]:
                errors.append(f"{path}: {attr}={raw!r}: {check['error']}")

    # Lane values: integers only; signs classify connected lanes.
    lane_checks = []
    for elem, path, parent in walk:
        if "lane" not in elem.attrib:
            continue
        raw = elem.attrib["lane"]
        lane_int = parse_int_attr(raw)
        check = {
            "element": elem.tag,
            "path": path,
            "parent_element": parent.tag if parent is not None else None,
            "raw": raw,
            "value": lane_int,
            "ok": lane_int is not None,
            "kind": None,
        }
        if lane_int is None:
            errors.append(f"{path}: invalid lane {raw!r} (must be an integer)")
        else:
            if lane_int > 0:
                check["kind"] = "positive"
            elif lane_int < 0:
                check["kind"] = "negative"
            else:
                check["kind"] = "zero"
                warnings.append(f"{path}: lane=0 (contained within parent, not anchored above/below)")
        lane_checks.append(check)

    style_ref_used = {
        raw
        for elem, _path, _parent in walk
        if elem.tag == "text-style" and (raw := elem.attrib.get("ref")) is not None
    }
    unused_resource_ids = sorted(
        rid for rid, record in resource_by_id.items() if rid not in used_resource_ids
    )
    unused_style_def_ids = sorted(
        sid for sid in style_defs if sid not in style_ref_used
    )

    # Duplicate-looking resources are reported, never removed or guessed away.
    duplicate_names = []
    names = defaultdict(list)
    for record in resource_records:
        if record["name"]:
            names[record["name"]].append(record["id"])
    for name, ids in sorted(names.items()):
        if len(ids) > 1:
            duplicate_names.append({"name": name, "ids": ids})
    duplicate_media_srcs = []
    srcs = defaultdict(list)
    for entry in media_refs:
        if entry["src"]:
            srcs[entry["src"]].append(entry["resource_id"])
    for src, ids in sorted(srcs.items()):
        if len(ids) > 1:
            duplicate_media_srcs.append({"src": src, "ids": ids})
            errors.append(
                f"duplicate media-rep src {src!r} referenced by resource IDs {ids}"
            )

    inventory = []
    for record in resource_records:
        inventory.append(
            {
                "id": record["id"],
                "tag": record["tag"],
                "name": record["name"],
                "used": record["id"] in used_resource_ids if record["id"] is not None else False,
                "ref_count": record["ref_count"],
                "media_rep_count": record["media_rep_count"],
                "media_srcs": list(record["media_srcs"]),
                "has_audio": record["has_audio"],
                "has_video": record["has_video"],
            }
        )

    counts = dict(Counter(record["tag"] for record in resource_records))
    ref_summary = {
        "total": len(ref_checks),
        "ref_total": sum(1 for r in ref_checks if r["attr"] == "ref"),
        "ref_resolved": sum(1 for r in ref_checks if r["attr"] == "ref" and r["ok"]),
        "format_total": sum(1 for r in ref_checks if r["attr"] == "format"),
        "format_resolved": sum(1 for r in ref_checks if r["attr"] == "format" and r["ok"]),
        "other_total": sum(1 for r in ref_checks if r["attr"] not in ("ref", "format")),
        "other_resolved": sum(
            1 for r in ref_checks if r["attr"] not in ("ref", "format") and r["ok"]
        ),
        "failed": sum(1 for r in ref_checks if not r["ok"]),
    }

    summary = {
        "ok": not errors,
        "counts": counts,
        "declared": len(resource_records),
        "resource_ids": [r["id"] for r in inventory],
        "inventory": inventory,
        "duplicate_resource_ids": duplicate_resource_ids,
        "duplicate_ids": duplicate_ids,
        "style_def_ids": sorted(style_defs),
        "duplicate_style_def_ids": style_def_duplicates,
        "unused_resource_ids": unused_resource_ids,
        "unused_style_def_ids": unused_style_def_ids,
        "duplicate_names": duplicate_names,
        "duplicate_media_srcs": duplicate_media_srcs,
        "idref_summary": ref_summary,
        "idref_checks": ref_checks,
        "lane_summary": {
            "total": len(lane_checks),
            "valid": sum(1 for lane in lane_checks if lane["ok"]),
            "invalid": [lane for lane in lane_checks if not lane["ok"]],
            "items": lane_checks,
        },
        "errors": errors,
        "warnings": warnings,
        "observations": observations,
    }
    return {
        "summary": summary,
        "resource_by_id": resource_by_id,
        "resource_records": resource_records,
        "style_defs": style_defs,
        "media_refs": media_refs,
        "errors": errors,
        "warnings": warnings,
        "observations": observations,
    }


def id_location_path(walk_by_elem, elem, fallback):
    found = walk_by_elem.get(id(elem))
    return found[0] if found else fallback


# ---------------------------------------------------------------------------
# Structure and connected anchors


def analyze_structure(root, walk, res_info, target, fps):
    errors = []
    warnings = []
    path_by_id = {id(elem): path for elem, path, _parent in walk}
    resource_by_id = res_info["resource_by_id"]

    structure = {
        "ok": False,
        "version": {"actual": None, "expected": TARGET_VERSION, "ok": False},
        "hierarchy": {
            "resources_count": 0,
            "libraries": 0,
            "events": 0,
            "projects": 0,
            "sequences": 0,
            "spines": 0,
            "event_name": None,
            "project_name": None,
            "chain": None,
            "ok": False,
        },
        "format": None,
        "sequence": None,
        "main_clips": [],
        "connected": {"overlays": [], "titles": [], "audio": [], "other": []},
        "lane_collisions": [],
        "errors": errors,
        "warnings": warnings,
    }

    if root.tag != "fcpxml":
        errors.append(f"root element is <{root.tag}>, expected <fcpxml>")
        return structure, errors, warnings

    version = root.attrib.get("version")
    structure["version"]["actual"] = version
    structure["version"]["ok"] = version == TARGET_VERSION
    if version is None:
        errors.append(f"<fcpxml> is missing version attribute (expected {TARGET_VERSION})")
    elif version != TARGET_VERSION:
        errors.append(f"<fcpxml> version={version!r}, expected {TARGET_VERSION!r}")

    resources_list = direct_children(root, "resources")
    libraries = direct_children(root, "library")
    structure["hierarchy"]["resources_count"] = len(resources_list)
    structure["hierarchy"]["libraries"] = len(libraries)
    if not resources_list:
        errors.append("hierarchy missing <resources> under <fcpxml>")
    elif len(resources_list) > 1:
        errors.append(f"hierarchy has multiple <resources> elements: {len(resources_list)}")

    library = None
    if not libraries:
        errors.append("hierarchy missing <library> under <fcpxml>")
    else:
        if len(libraries) > 1:
            errors.append(f"hierarchy has multiple <library> elements: {len(libraries)}")
        library = libraries[0]

    event = None
    if library is not None:
        events = direct_children(library, "event")
        structure["hierarchy"]["events"] = len(events)
        if not events:
            errors.append("hierarchy missing <event> under <library>")
        else:
            if len(events) > 1:
                errors.append(f"hierarchy has multiple <event> elements: {len(events)}")
            event = events[0]
            structure["hierarchy"]["event_name"] = event.attrib.get("name")

    project = None
    if event is not None:
        projects = direct_children(event, "project")
        structure["hierarchy"]["projects"] = len(projects)
        if not projects:
            errors.append("hierarchy missing <project> under <event>")
        else:
            if len(projects) > 1:
                errors.append(f"hierarchy has multiple <project> elements: {len(projects)}")
            project = projects[0]
            structure["hierarchy"]["project_name"] = project.attrib.get("name")

    sequence = None
    if project is not None:
        sequences = direct_children(project, "sequence")
        structure["hierarchy"]["sequences"] = len(sequences)
        if not sequences:
            errors.append("hierarchy missing <sequence> under <project>")
        else:
            if len(sequences) > 1:
                errors.append(f"hierarchy has multiple <sequence> elements: {len(sequences)}")
            sequence = sequences[0]

    spine = None
    if sequence is not None:
        spines = direct_children(sequence, "spine")
        structure["hierarchy"]["spines"] = len(spines)
        if not spines:
            errors.append("hierarchy missing <spine> under <sequence>")
        else:
            if len(spines) > 1:
                errors.append(f"hierarchy has multiple <spine> elements: {len(spines)}")
            spine = spines[0]

    chain_parts = []
    if resources_list:
        chain_parts.append("resources")
    if library is not None:
        chain_parts.append("library")
    if event is not None:
        chain_parts.append("event")
    if project is not None:
        chain_parts.append("project")
    if sequence is not None:
        chain_parts.append("sequence")
    if spine is not None:
        chain_parts.append("spine")
    structure["hierarchy"]["chain"] = "/".join(chain_parts) if chain_parts else None
    structure["hierarchy"]["ok"] = (
        len(resources_list) == 1
        and len(libraries) == 1
        and structure["hierarchy"]["events"] == 1
        and structure["hierarchy"]["projects"] == 1
        and structure["hierarchy"]["sequences"] == 1
        and structure["hierarchy"]["spines"] == 1
        and not any("hierarchy" in e for e in errors)
    )

    # Format parameters and sequence timing.
    format_elements = {
        rec["id"]: rec for rec in res_info["resource_records"] if rec["tag"] == "format" and rec["id"]
    }
    format_record = None
    seq_duration_info = None
    seq_tc_start = None
    if sequence is not None:
        seq_format_ref = sequence.attrib.get("format")
        if seq_format_ref is None:
            errors.append("<sequence> is missing format attribute")
        else:
            format_record = format_elements.get(seq_format_ref)
            if format_record is None:
                errors.append(
                    f"<sequence> format={seq_format_ref!r} does not resolve to a <format> resource"
                )
        raw_duration = sequence.attrib.get("duration")
        if raw_duration is None:
            errors.append("<sequence> is missing duration attribute")
        else:
            try:
                seq_duration_info = make_time_info(raw_duration, fps)
            except ValueError as exc:
                errors.append(f"<sequence> invalid duration {raw_duration!r}: {exc}")
        raw_tc_start = sequence.attrib.get("tcStart")
        if raw_tc_start is not None:
            try:
                seq_tc_start = make_time_info(raw_tc_start, fps)
            except ValueError as exc:
                errors.append(f"<sequence> invalid tcStart {raw_tc_start!r}: {exc}")

    target_width = int(target.get("width", DEFAULT_WIDTH))
    target_height = int(target.get("height", DEFAULT_HEIGHT))
    target_fps = fps
    expected_frame_duration = 1 / target_fps

    if format_record is not None:
        elem = format_record["_elem"]
        raw_fd = elem.attrib.get("frameDuration")
        fd_seconds = None
        fd_error = None
        if raw_fd is None:
            fd_error = "<format> is missing frameDuration"
            errors.append(fd_error)
        else:
            try:
                fd_seconds = parse_time_seconds(raw_fd)
            except ValueError as exc:
                fd_error = f"<format> invalid frameDuration {raw_fd!r}: {exc}"
                errors.append(fd_error)
        raw_width = elem.attrib.get("width")
        raw_height = elem.attrib.get("height")
        width = parse_int_attr(raw_width)
        height = parse_int_attr(raw_height)
        if raw_width is None:
            errors.append("<format> is missing width")
        elif width is None:
            errors.append(f"<format> invalid width {raw_width!r}")
        if raw_height is None:
            errors.append("<format> is missing height")
        elif height is None:
            errors.append(f"<format> invalid height {raw_height!r}")

        checks = {
            "width": width == target_width,
            "height": height == target_height,
            "frameDuration": fd_seconds == expected_frame_duration if fd_seconds is not None else False,
        }
        if width is not None and width != target_width:
            errors.append(f"<format> width={width}, expected {target_width}")
        if height is not None and height != target_height:
            errors.append(f"<format> height={height}, expected {target_height}")
        if fd_seconds is not None and fd_seconds != expected_frame_duration:
            errors.append(
                f"<format> frameDuration={raw_fd!r} ({fd_seconds}s), "
                f"expected 1/{target_fps.numerator if target_fps.denominator == 1 else target_fps}fps "
                f"= {expected_frame_duration}s"
            )
        derived_fps = None
        if fd_seconds not in (None, 0):
            derived = 1 / fd_seconds
            derived_fps = {
                "num": derived.numerator,
                "den": derived.denominator,
                "value": float(derived),
            }
        structure["format"] = {
            "id": format_record["id"],
            "name": format_record["name"],
            "width": width,
            "raw_width": raw_width,
            "height": height,
            "raw_height": raw_height,
            "frameDuration": {
                "raw": raw_fd,
                "seconds": frac_json(fd_seconds) if fd_seconds is not None else None,
                "timecode_per_frame": format_timecode(Fraction(1), target_fps),
                "error": fd_error,
            },
            "derived_fps": derived_fps,
            "expected": {
                "width": target_width,
                "height": target_height,
                "frameDuration_seconds": frac_json(expected_frame_duration),
                "fps": f"{target_fps.numerator}/{target_fps.denominator}",
            },
            "checks": checks,
            "ok": all(checks.values()) and fd_seconds is not None,
        }
    else:
        if sequence is not None:
            errors.append("no resolved <format> resource for <sequence>")

    if sequence is not None:
        structure["sequence"] = {
            "format_ref": sequence.attrib.get("format"),
            "duration": seq_duration_info,
            "tcStart": seq_tc_start,
            "tcFormat": sequence.attrib.get("tcFormat"),
            "audioLayout": sequence.attrib.get("audioLayout"),
            "audioRate": sequence.attrib.get("audioRate"),
        }

    # Main spine asset-clips.
    spine_children = list(spine) if spine is not None else []
    direct_asset_clips = [child for child in spine_children if child.tag == "asset-clip"]
    non_asset_children = [child.tag for child in spine_children if child.tag != "asset-clip"]
    if non_asset_children:
        warnings.append(
            f"spine has non-asset-clip direct child element(s): {', '.join(non_asset_children)}"
        )
    if spine is not None and not direct_asset_clips:
        errors.append("spine contains no <asset-clip>")
    if len(direct_asset_clips) != 4:
        warnings.append(f"main spine has {len(direct_asset_clips)} asset-clips (T01 expects 4)")

    def parse_required_time(elem, attr, label, path):
        raw = elem.attrib.get(attr)
        if raw is None:
            errors.append(f"{label}: missing required {attr} attribute ({path})")
            return None
        try:
            return make_time_info(raw, fps)
        except ValueError as exc:
            errors.append(f"{label}: invalid {attr}={raw!r} ({path}): {exc}")
            return None

    def parse_int_lane(elem, label, path):
        raw = elem.attrib.get("lane")
        if raw is None:
            errors.append(f"{label}: connected clip is missing lane attribute ({path})")
            return None, None
        value = parse_int_attr(raw)
        if value is None:
            errors.append(f"{label}: invalid lane={raw!r} ({path}); must be an integer")
            return raw, None
        return raw, value

    def resource_fields(ref):
        resource = resource_by_id.get(ref) if ref else None
        return {
            "ref": ref,
            "resource_name": resource["name"] if resource else None,
            "resource_tag": resource["tag"] if resource else None,
            "resource_has_audio": resource["has_audio"] if resource else None,
            "resource_has_video": resource["has_video"] if resource else None,
        }

    overlay_index = 0
    audio_index = 0
    title_index = 0

    for index, clip in enumerate(direct_asset_clips):
        label = f"c{index + 1}"
        clip_path = path_by_id.get(id(clip), f"spine/asset-clip[{index}]")
        ref = clip.attrib.get("ref")
        res_fields = resource_fields(ref)
        if res_fields["resource_tag"] != "asset":
            errors.append(
                f"main clip {label}: ref={ref!r} does not resolve to an <asset> resource "
                f"(resolved tag={res_fields['resource_tag']!r})"
            )
        offset = parse_required_time(clip, "offset", f"main clip {label}", clip_path)
        start = parse_required_time(clip, "start", f"main clip {label}", clip_path)
        duration = parse_required_time(clip, "duration", f"main clip {label}", clip_path)

        clip_record = {
            "index": index + 1,
            "id": label,
            "path": clip_path,
            "_element_id": id(clip),
            "offset": offset,
            "start": start,
            "duration": duration,
            "offset_frames": offset["frames"] if offset else None,
            "offset_timecode": offset["timecode"] if offset else None,
            "start_frames": start["frames"] if start else None,
            "start_timecode": start["timecode"] if start else None,
            "duration_frames": duration["frames"] if duration else None,
            "duration_timecode": duration["timecode"] if duration else None,
            "_offset_frames": offset["_frames"] if offset else None,
            "_start_frames": start["_frames"] if start else None,
            "_duration_frames": duration["_frames"] if duration else None,
            "children_tags": [child.tag for child in list(clip)],
            "connected": [],
        }
        clip_record.update(res_fields)
        structure["main_clips"].append(clip_record)

        offset_frames = offset["_frames"] if offset else None
        duration_frames = duration["_frames"] if duration else None
        start_frames = start["_frames"] if start else None

        for child_index, child in enumerate(list(clip)):
            child_path = path_by_id.get(id(child), f"{clip_path}/{child.tag}[{child_index}]")
            if child.tag == "asset-clip":
                ov_like = child.attrib.get("lane") is not None
                if not ov_like:
                    errors.append(
                        f"connected asset-clip under {label} is missing lane attribute ({child_path})"
                    )
                    continue
                raw_lane, lane = parse_int_lane(child, f"connected asset-clip under {label}", child_path)
                c_ref = child.attrib.get("ref")
                c_res = resource_fields(c_ref)
                if c_res["resource_tag"] != "asset":
                    errors.append(
                        f"connected asset-clip under {label}: ref={c_ref!r} does not resolve to "
                        f"an <asset> resource (resolved tag={c_res['resource_tag']!r})"
                    )
                c_offset = parse_required_time(child, "offset", f"connected asset-clip under {label}", child_path)
                c_start = parse_required_time(child, "start", f"connected asset-clip under {label}", child_path)
                c_duration = parse_required_time(child, "duration", f"connected asset-clip under {label}", child_path)
                db, db_raw, db_error = parse_db_volume(child)
                if db_error:
                    errors.append(f"connected asset-clip under {label}: {db_error} ({child_path})")
                scale_elem = child.find("adjust-transform")
                scale_raw = scale_elem.attrib.get("scale") if scale_elem is not None else None
                inferred_abs = None
                if offset_frames is not None and c_offset is not None:
                    inferred_abs = offset_frames + c_offset["_frames"]
                rec = {
                    "label": None,
                    "path": child_path,
                    "parent_index": index + 1,
                    "parent_id": label,
                    "lane": lane,
                    "lane_raw": raw_lane,
                    "offset": c_offset,
                    "offset_frames": c_offset["frames"] if c_offset else None,
                    "offset_timecode": c_offset["timecode"] if c_offset else None,
                    "inferred_absolute_start_frames": frac_json(inferred_abs) if inferred_abs is not None else None,
                    "inferred_absolute_start_timecode": format_timecode(inferred_abs, fps) if inferred_abs is not None else None,
                    "parent_start_frames": frac_json(offset_frames) if offset_frames is not None else None,
                    "parent_duration_frames": frac_json(duration_frames) if duration_frames is not None else None,
                    "relative_offset_within_parent_duration": (
                        c_offset["_frames"] < duration_frames
                        if c_offset is not None and duration_frames is not None
                        else None
                    ),
                    "start": c_start,
                    "start_frames": c_start["frames"] if c_start else None,
                    "start_timecode": c_start["timecode"] if c_start else None,
                    "duration": c_duration,
                    "duration_frames": c_duration["frames"] if c_duration else None,
                    "duration_timecode": c_duration["timecode"] if c_duration else None,
                    "adjust_volume_raw": db_raw,
                    "adjust_volume_db": db,
                    "muted": db is not None and db <= -95.9,
                    "adjust_transform_scale": scale_raw,
                    "_relative_frames": c_offset["_frames"] if c_offset else None,
                    "_duration_frames": c_duration["_frames"] if c_duration else None,
                    "_inferred_abs_frames": inferred_abs,
                }
                rec.update(c_res)
                if lane is not None and lane > 0:
                    overlay_index += 1
                    rec["label"] = f"ov{overlay_index}"
                    structure["connected"]["overlays"].append(rec)
                elif lane is not None and lane < 0:
                    audio_index += 1
                    rec["label"] = f"music{audio_index}"
                    structure["connected"]["audio"].append(rec)
                else:
                    rec["label"] = f"nested{len(structure['connected']['other']) + 1}"
                    if lane == 0:
                        warnings.append(
                            f"{child_path}: connected asset-clip lane=0 (contained within parent)"
                        )
                    structure["connected"]["other"].append(rec)
                clip_record["connected"].append({"tag": "asset-clip", "lane": lane, "label": rec["label"]})

            elif child.tag == "title":
                raw_lane, lane = parse_int_lane(child, f"title under {label}", child_path)
                if lane is not None and lane <= 0:
                    errors.append(
                        f"title under {label}: lane={lane} is not a positive connected lane ({child_path})"
                    )
                c_offset = parse_required_time(child, "offset", f"title under {label}", child_path)
                c_duration = parse_required_time(child, "duration", f"title under {label}", child_path)
                c_start = None
                if "start" in child.attrib:
                    c_start = parse_required_time(child, "start", f"title under {label}", child_path)
                c_ref = child.attrib.get("ref")
                c_res = resource_fields(c_ref)
                if c_res["resource_tag"] not in ("effect", None):
                    errors.append(
                        f"title under {label}: ref={c_ref!r} resolves to <{c_res['resource_tag']}>, "
                        f"expected <effect>"
                    )
                if c_ref and c_res["resource_tag"] is None:
                    errors.append(f"title under {label}: ref={c_ref!r} does not resolve to an effect resource")

                texts = []
                style_refs = []
                for text_elem in direct_children(child, "text"):
                    texts.append("".join(text_elem.itertext()))
                    for style_use in text_elem.iter("text-style"):
                        style_ref = style_use.attrib.get("ref")
                        if style_ref is not None:
                            style_refs.append(style_ref)
                text_value = "".join(texts)
                local_style_defs = []
                local_def_ids = set()
                for def_elem in direct_children(child, "text-style-def"):
                    sid = def_elem.attrib.get("id")
                    inner_styles = direct_children(def_elem, "text-style")
                    local_style_defs.append(
                        {
                            "id": sid,
                            "style_count": len(inner_styles),
                            "first_style_attrs": (
                                dict(inner_styles[0].attrib) if inner_styles else None
                            ),
                        }
                    )
                    if sid is None:
                        errors.append(f"title under {label}: <text-style-def> missing id ({child_path})")
                    else:
                        local_def_ids.add(sid)
                    if len(inner_styles) != 1:
                        errors.append(
                            f"title under {label}: <text-style-def id={sid!r}> has "
                            f"{len(inner_styles)} <text-style> children, expected 1 ({child_path})"
                        )
                style_refs_resolved = True
                for style_ref in style_refs:
                    if style_ref in local_def_ids:
                        continue
                    style_refs_resolved = False
                    if style_ref in res_info["style_defs"]:
                        detail = "matching <text-style-def> exists only outside this title"
                    else:
                        detail = "no matching <text-style-def> exists"
                    errors.append(
                        f"title under {label}: <text-style ref={style_ref!r}> unresolved: {detail} ({child_path})"
                    )
                if not style_refs and not local_style_defs:
                    warnings.append(f"title under {label}: no text-style refs or text-style-def ({child_path})")
                for def_item in local_style_defs:
                    if def_item["id"] is not None and def_item["id"] not in style_refs:
                        warnings.append(
                            f"title under {label}: <text-style-def id={def_item['id']!r}> is not referenced "
                            f"by a <text-style ref> in this title"
                        )

                inferred_abs = None
                if offset_frames is not None and c_offset is not None:
                    inferred_abs = offset_frames + c_offset["_frames"]
                title_index += 1
                cap_label = f"cap{title_index}"
                rec = {
                    "label": cap_label,
                    "path": child_path,
                    "parent_index": index + 1,
                    "parent_id": label,
                    "lane": lane,
                    "lane_raw": raw_lane,
                    "offset": c_offset,
                    "offset_frames": c_offset["frames"] if c_offset else None,
                    "offset_timecode": c_offset["timecode"] if c_offset else None,
                    "inferred_absolute_start_frames": frac_json(inferred_abs) if inferred_abs is not None else None,
                    "inferred_absolute_start_timecode": format_timecode(inferred_abs, fps) if inferred_abs is not None else None,
                    "parent_start_frames": frac_json(offset_frames) if offset_frames is not None else None,
                    "parent_duration_frames": frac_json(duration_frames) if duration_frames is not None else None,
                    "relative_offset_within_parent_duration": (
                        c_offset["_frames"] < duration_frames
                        if c_offset is not None and duration_frames is not None
                        else None
                    ),
                    "start": c_start,
                    "start_frames": c_start["frames"] if c_start else None,
                    "duration": c_duration,
                    "duration_frames": c_duration["frames"] if c_duration else None,
                    "duration_timecode": c_duration["timecode"] if c_duration else None,
                    "text": text_value,
                    "texts": texts,
                    "style_refs": style_refs,
                    "style_defs": local_style_defs,
                    "style_refs_resolved": style_refs_resolved,
                    "_relative_frames": c_offset["_frames"] if c_offset else None,
                    "_duration_frames": c_duration["_frames"] if c_duration else None,
                    "_inferred_abs_frames": inferred_abs,
                }
                rec.update(c_res)
                structure["connected"]["titles"].append(rec)
                clip_record["connected"].append({"tag": "title", "lane": lane, "label": cap_label})

            elif "lane" in child.attrib:
                # Record any other explicitly connected element for lane completeness.
                raw_lane, lane = parse_int_lane(child, f"connected <{child.tag}> under {label}", child_path)
                structure["connected"]["other"].append(
                    {
                        "label": f"other{len(structure['connected']['other']) + 1}",
                        "tag": child.tag,
                        "path": child_path,
                        "parent_index": index + 1,
                        "parent_id": label,
                        "lane": lane,
                        "lane_raw": raw_lane,
                    }
                )

    # Lane collisions among connected items: same parent, same lane, overlapping
    # parent-local intervals.
    connected_all = []
    for group in ("overlays", "titles", "audio", "other"):
        for item in structure["connected"][group]:
            if item.get("_relative_frames") is not None and item.get("_duration_frames") is not None:
                connected_all.append((group, item))
    collisions = []
    for i in range(len(connected_all)):
        group_a, a = connected_all[i]
        a_start = a["_relative_frames"]
        a_end = a_start + a["_duration_frames"]
        for j in range(i + 1, len(connected_all)):
            group_b, b = connected_all[j]
            if a.get("lane") is None or a.get("lane") != b.get("lane"):
                continue
            if a.get("parent_index") != b.get("parent_index"):
                continue
            b_start = b["_relative_frames"]
            b_end = b_start + b["_duration_frames"]
            if a_start < b_end and b_start < a_end:
                collision = {
                    "parent_id": a.get("parent_id"),
                    "lane": a.get("lane"),
                    "first": f"{group_a}:{a.get('label') or a.get('path')}",
                    "second": f"{group_b}:{b.get('label') or b.get('path')}",
                }
                collisions.append(collision)
                errors.append(
                    f"connected lane collision in parent {a.get('parent_id')} lane={a.get('lane')}: "
                    f"{collision['first']} overlaps {collision['second']}"
                )
    structure["lane_collisions"] = collisions

    structure["errors"] = errors
    structure["warnings"] = warnings
    structure["ok"] = not errors
    return structure, errors, warnings


# ---------------------------------------------------------------------------
# T01 reference comparison


def expected_parent_index(expected_clips, timeline_start: int):
    for index, clip in enumerate(expected_clips):
        start, end = clip["timeline"]
        if start <= timeline_start < end:
            return index
    return None


def expected_cut_points(expected_clips):
    cuts = set()
    for clip in expected_clips:
        for value in clip["timeline"]:
            if value != 0:
                cuts.add(value)
    return sorted(cuts)


def compare_reference(expected, structure, res_info, fps):
    findings = []

    def add_finding(kind, ident, sort_frame, message, **fields):
        sort_fraction = Fraction(sort_frame)
        finding = {
            "kind": kind,
            "id": ident,
            "sort_frame": frac_json(sort_fraction),
            "timecode": format_timecode(sort_fraction, fps),
            "message": message,
        }
        finding.update(fields)
        finding["_sort_fraction"] = sort_fraction
        findings.append(finding)

    def frames_of(info):
        return info["_frames"] if info else None

    def display_tc(value):
        return format_timecode(value, fps) if value is not None else None

    expected_clips = list(expected.get("clips", []))
    expected_overlays = list(expected.get("overlays", []))
    expected_captions = list(expected.get("captions", []))
    expected_audio = list(expected.get("audio", []))
    expected_markers = list(expected.get("markers", []))
    target_sequence = expected.get("sequence", {})

    result = {
        "available": True,
        "pass": True,
        "fps": f"{fps.numerator}/{fps.denominator}",
        "checks": {},
        "findings": findings,
    }

    # Sequence duration.
    actual_seq_frames = None
    if structure.get("sequence") and structure["sequence"].get("duration"):
        actual_seq_frames = structure["sequence"]["duration"]["_frames"]
    expected_seq_frames = (
        Fraction(target_sequence["frames"]) if target_sequence.get("frames") is not None else None
    )
    seq_ok = True
    if expected_seq_frames is not None and actual_seq_frames is not None:
        seq_ok = actual_seq_frames == expected_seq_frames
        if not seq_ok:
            add_finding(
                "sequence_duration",
                "sequence",
                0,
                f"sequence duration is {frac_json(actual_seq_frames)}f ({display_tc(actual_seq_frames)}) "
                f"vs expected {frac_json(expected_seq_frames)}f ({display_tc(expected_seq_frames)}), "
                f"delta {delta_text(actual_seq_frames - expected_seq_frames, fps)}",
                expected_frame=frac_json(expected_seq_frames),
                actual_frame=frac_json(actual_seq_frames),
                expected_timecode=display_tc(expected_seq_frames),
                actual_timecode=display_tc(actual_seq_frames),
                delta_frames=frac_json(actual_seq_frames - expected_seq_frames),
            )
    result["checks"]["sequence_duration"] = {
        "ok": seq_ok,
        "expected_frames": frac_json(expected_seq_frames),
        "actual_frames": frac_json(actual_seq_frames),
    }

    # Main spine clips.
    actual_clips = structure.get("main_clips", [])
    main_results = []
    main_ok = len(actual_clips) == len(expected_clips)
    main_ref_by_asset = defaultdict(list)
    main_count = max(len(actual_clips), len(expected_clips))
    for index in range(main_count):
        exp = expected_clips[index] if index < len(expected_clips) else None
        act = actual_clips[index] if index < len(actual_clips) else None
        entry = {"index": index + 1, "id": f"c{index + 1}"}
        if exp is None:
            main_ok = False
            actual_start = frames_of(act.get("offset")) if act else Fraction(0)
            add_finding(
                "main_clip_unexpected",
                entry["id"],
                actual_start if actual_start is not None else 0,
                f"unexpected extra main spine asset-clip {entry['id']}",
                actual_frame=frac_json(actual_start),
            )
            main_results.append(entry)
            continue
        exp_start = Fraction(exp["timeline"][0])
        exp_end = Fraction(exp["timeline"][1])
        exp_duration = exp_end - exp_start
        exp_source_start = Fraction(exp["source"][0])
        entry.update(
            {
                "expected": {
                    "offset_frames": frac_json(exp_start),
                    "offset_timecode": display_tc(exp_start),
                    "start_frames": frac_json(exp_source_start),
                    "start_timecode": display_tc(exp_source_start),
                    "duration_frames": frac_json(exp_duration),
                    "duration_timecode": display_tc(exp_duration),
                    "asset_id": exp.get("asset_id"),
                }
            }
        )
        if act is None:
            main_ok = False
            add_finding(
                "main_clip_missing",
                exp.get("id", entry["id"]),
                exp_start,
                f"main spine clip {exp.get('id', entry['id'])} missing; expected offset "
                f"{frac_json(exp_start)}f ({display_tc(exp_start)}), start {frac_json(exp_source_start)}f, "
                f"duration {frac_json(exp_duration)}f",
                expected_frame=frac_json(exp_start),
                expected_timecode=display_tc(exp_start),
            )
            main_results.append(entry)
            continue

        act_start = frames_of(act.get("offset"))
        act_source_start = frames_of(act.get("start"))
        act_duration = frames_of(act.get("duration"))
        entry["actual"] = {
            "resource": act.get("resource_name"),
            "ref": act.get("ref"),
            "offset_frames": frac_json(act_start),
            "offset_timecode": display_tc(act_start),
            "start_frames": frac_json(act_source_start),
            "start_timecode": display_tc(act_source_start),
            "duration_frames": frac_json(act_duration),
            "duration_timecode": display_tc(act_duration),
        }
        checks = {
            "offset": act_start == exp_start,
            "start": act_source_start == exp_source_start,
            "duration": act_duration == exp_duration,
        }
        entry["checks"] = checks
        entry["matches"] = all(checks.values())
        if act.get("ref") and exp.get("asset_id"):
            main_ref_by_asset[exp["asset_id"]].append(act.get("ref"))
        if not entry["matches"]:
            main_ok = False
            parts = []
            if act_start != exp_start:
                parts.append(
                    f"offset {frac_json(act_start)}f vs {frac_json(exp_start)}f"
                    + (f" ({delta_text(act_start - exp_start, fps)})" if act_start is not None else "")
                )
            if act_source_start != exp_source_start:
                parts.append(
                    f"start {frac_json(act_source_start)}f vs {frac_json(exp_source_start)}f"
                    + (
                        f" ({delta_text(act_source_start - exp_source_start, fps)})"
                        if act_source_start is not None
                        else ""
                    )
                )
            if act_duration != exp_duration:
                parts.append(
                    f"duration {frac_json(act_duration)}f vs {frac_json(exp_duration)}f"
                    + (f" ({delta_text(act_duration - exp_duration, fps)})" if act_duration is not None else "")
                )
            add_finding(
                "main_clip_timing",
                exp.get("id", entry["id"]),
                exp_start,
                f"main clip {exp.get('id', entry['id'])} timing mismatch: " + "; ".join(parts),
                expected_frame=frac_json(exp_start),
                actual_frame=frac_json(act_start),
                expected_timecode=display_tc(exp_start),
                actual_timecode=display_tc(act_start),
            )
        main_results.append(entry)

    # Repeated expected asset IDs must use one actual resource ref, and
    # different expected asset IDs must not share a ref.
    asset_identity_ok = True
    expected_asset_refs = {}
    for asset_id, refs in sorted(main_ref_by_asset.items()):
        unique = sorted(set(refs))
        expected_asset_refs[asset_id] = unique
        if len(unique) > 1:
            asset_identity_ok = False
            first_clip = next((c for c in expected_clips if c.get("asset_id") == asset_id), {})
            frame = first_clip.get("timeline", [0])[0]
            add_finding(
                "asset_identity_inconsistent",
                str(asset_id),
                frame,
                f"expected asset {asset_id!r} maps to multiple resource refs {unique}",
                expected_frame=frame,
                actual_frame=frame,
            )
    seen_refs = {}
    for asset_id, refs in expected_asset_refs.items():
        for ref in refs:
            if ref in seen_refs and seen_refs[ref] != asset_id:
                asset_identity_ok = False
                first_clip = next((c for c in expected_clips if c.get("asset_id") == asset_id), {})
                frame = first_clip.get("timeline", [0])[0]
                add_finding(
                    "asset_identity_collision",
                    str(asset_id),
                    frame,
                    f"expected assets {seen_refs[ref]!r} and {asset_id!r} share resource ref {ref!r}",
                    expected_frame=frame,
                    actual_frame=frame,
                )
            seen_refs[ref] = asset_id
    result["checks"]["main_track"] = {
        "ok": main_ok and asset_identity_ok,
        "matched": sum(1 for item in main_results if item.get("matches")),
        "total": len(expected_clips),
        "expected_asset_refs": expected_asset_refs,
        "asset_identity_ok": asset_identity_ok,
        "clips": main_results,
    }

    # Parent source-in frame helper (for factual delta note, not a fix).
    def actual_parent_source_in(parent_index):
        if parent_index is None or parent_index < 0 or parent_index >= len(actual_clips):
            return None
        return frames_of(actual_clips[parent_index].get("start"))

    # Overlay ov1 (first expected overlay; Cutline fixture has exactly one).
    expected_overlay = expected_overlays[0] if expected_overlays else None
    actual_overlays = structure.get("connected", {}).get("overlays", [])
    if expected_overlay is not None:
        exp_timeline_start = int(expected_overlay["timeline"][0])
        exp_timeline_end = int(expected_overlay["timeline"][1])
        exp_start = Fraction(exp_timeline_start)
        exp_duration = Fraction(exp_timeline_end - exp_timeline_start)
        exp_source_start = Fraction(expected_overlay["source"][0])
        exp_parent_index = expected_parent_index(expected_clips, exp_timeline_start)
        if exp_parent_index is not None:
            exp_parent_id = expected_clips[exp_parent_index].get("id", f"c{exp_parent_index + 1}")
            exp_parent_start = Fraction(expected_clips[exp_parent_index]["timeline"][0])
            exp_relative = exp_start - exp_parent_start
        else:
            exp_parent_id = None
            exp_parent_start = None
            exp_relative = None
        exp_lane = expected_overlay["track"] - 1 if isinstance(expected_overlay.get("track"), int) else None
        exp_muted = expected_overlay.get("muted")
        exp_asset_id = expected_overlay.get("asset_id")
        expected_refs = expected_asset_refs.get(exp_asset_id, [])
        exp_resource_ref = expected_refs[0] if len(expected_refs) == 1 else None
        cuts = expected_cut_points(expected_clips)
        exp_crossed_cuts = [
            cut for cut in cuts if exp_timeline_start < cut < exp_timeline_end
        ]
        overlay_result = {
            "id": expected_overlay.get("id", "ov1"),
            "ok": False,
            "expected": {
                "parent_id": exp_parent_id,
                "parent_timeline_start_frame": frac_json(exp_parent_start),
                "parent_timeline_start_timecode": display_tc(exp_parent_start),
                "relative_offset_frames": frac_json(exp_relative),
                "relative_offset_timecode": display_tc(exp_relative),
                "absolute_timeline_start_frame": frac_json(exp_start),
                "absolute_timeline_timecode": display_tc(exp_start),
                "absolute_timeline_end_frame": frac_json(Fraction(exp_timeline_end)),
                "duration_frames": frac_json(exp_duration),
                "duration_timecode": display_tc(exp_duration),
                "source_start_frame": frac_json(exp_source_start),
                "source_start_timecode": display_tc(exp_source_start),
                "lane": exp_lane,
                "muted": exp_muted,
                "asset_id": exp_asset_id,
                "expected_resource_ref": exp_resource_ref,
                "crossed_cuts": exp_crossed_cuts,
                "crosses_cut_875": 875 in exp_crossed_cuts,
            },
            "actual": None,
            "checks": {},
            "deltas": {},
            "parent_source_in_frames": None,
            "delta_matches_parent_source_in": None,
        }
        extra_overlays = list(actual_overlays)
        selected_overlay = None
        if actual_overlays:
            def overlay_identity_ok(act):
                parent_match = (
                    act.get("parent_id") == exp_parent_id
                    and act.get("parent_index")
                    == (exp_parent_index + 1 if exp_parent_index is not None else None)
                )
                resource_match = exp_resource_ref is None or act.get("ref") == exp_resource_ref
                lane_match = act.get("lane") == exp_lane
                return parent_match and resource_match and lane_match

            def overlay_candidate_key(indexed_act):
                act_index, act = indexed_act
                rel = frames_of(act.get("offset"))
                distance = (
                    abs(rel - exp_relative)
                    if rel is not None and exp_relative is not None
                    else Fraction(10 ** 9)
                )
                stable_matches = sum(
                    bool(value)
                    for value in (
                        act.get("muted") == exp_muted,
                        frames_of(act.get("duration")) == exp_duration,
                        frames_of(act.get("start")) == exp_source_start,
                    )
                )
                return (stable_matches, -distance, -act_index)

            eligible_overlays = [
                pair for pair in enumerate(actual_overlays) if overlay_identity_ok(pair[1])
            ]
            if eligible_overlays:
                ranked_overlays = sorted(
                    eligible_overlays, key=overlay_candidate_key, reverse=True
                )
                selected_overlay_index, selected_overlay = ranked_overlays[0]
                extra_overlays = [
                    item
                    for idx, item in enumerate(actual_overlays)
                    if idx != selected_overlay_index
                ]
        if selected_overlay is None:
            overlay_result["ok"] = False
            add_finding(
                "overlay_missing",
                overlay_result["id"],
                exp_start,
                f"{overlay_result['id']}: no connected positive-lane asset-clip emitted; expected "
                f"parent {exp_parent_id} relative offset {frac_json(exp_relative)}f "
                f"({display_tc(exp_relative)}), absolute {frac_json(exp_start)}f ({display_tc(exp_start)})",
                expected_frame=frac_json(exp_start),
                expected_timecode=display_tc(exp_start),
            )
        else:
            act = selected_overlay
            act_parent_index = act.get("parent_index")
            act_parent_idx0 = act_parent_index - 1 if act_parent_index else None
            act_parent_id = act.get("parent_id")
            act_parent_start = frames_of(actual_clips[act_parent_idx0].get("offset")) if act_parent_idx0 is not None and act_parent_idx0 < len(actual_clips) else None
            act_parent_duration = frames_of(actual_clips[act_parent_idx0].get("duration")) if act_parent_idx0 is not None and act_parent_idx0 < len(actual_clips) else None
            act_relative = frames_of(act.get("offset"))
            act_duration = frames_of(act.get("duration"))
            act_source_start = frames_of(act.get("start"))
            act_abs = act.get("_inferred_abs_frames")
            act_lane = act.get("lane")
            act_muted = act.get("muted")
            act_ref = act.get("ref")
            act_end = act_abs + act_duration if act_abs is not None and act_duration is not None else None
            act_crossed_cuts = []
            if act_abs is not None and act_end is not None:
                act_crossed_cuts = [
                    cut for cut in cuts if act_abs < cut < act_end
                ]
            overlay_result["actual"] = {
                "parent_id": act_parent_id,
                "parent_timeline_start_frame": frac_json(act_parent_start),
                "parent_timeline_start_timecode": display_tc(act_parent_start),
                "parent_duration_frames": frac_json(act_parent_duration),
                "relative_offset_frames": frac_json(act_relative),
                "relative_offset_timecode": display_tc(act_relative),
                "inferred_absolute_start_frame": frac_json(act_abs),
                "inferred_absolute_start_timecode": display_tc(act_abs),
                "inferred_absolute_end_frame": frac_json(act_end),
                "duration_frames": frac_json(act_duration),
                "duration_timecode": display_tc(act_duration),
                "source_start_frame": frac_json(act_source_start),
                "source_start_timecode": display_tc(act_source_start),
                "lane": act_lane,
                "muted": act_muted,
                "adjust_volume_raw": act.get("adjust_volume_raw"),
                "resource": act.get("resource_name"),
                "ref": act_ref,
                "relative_offset_within_parent_duration": act.get("relative_offset_within_parent_duration"),
                "crossed_cuts": act_crossed_cuts,
                "crosses_cut_875": 875 in act_crossed_cuts,
            }
            checks = {
                "parent": act_parent_id == exp_parent_id,
                "relative_offset": act_relative == exp_relative,
                "absolute_start": act_abs == exp_start,
                "duration": act_duration == exp_duration,
                "source_start": act_source_start == exp_source_start,
                "lane": act_lane == exp_lane,
                "muted": act_muted == exp_muted,
                "resource": (act_ref == exp_resource_ref) if exp_resource_ref is not None else True,
            }
            overlay_result["checks"] = checks
            if act_relative is not None and exp_relative is not None:
                overlay_result["deltas"]["relative_offset_frames"] = frac_json(act_relative - exp_relative)
            if act_abs is not None:
                overlay_result["deltas"]["absolute_start_frames"] = frac_json(act_abs - exp_start)
            if act_duration is not None:
                overlay_result["deltas"]["duration_frames"] = frac_json(act_duration - exp_duration)
            parent_in = actual_parent_source_in(act_parent_idx0)
            overlay_result["parent_source_in_frames"] = frac_json(parent_in)
            if act_relative is not None and exp_relative is not None and parent_in is not None:
                overlay_result["delta_matches_parent_source_in"] = (
                    act_relative - exp_relative == parent_in and parent_in != 0
                )
            overlay_result["ok"] = all(checks.values())
            # Emit individual findings for any mismatch.
            if not checks["parent"]:
                add_finding(
                    "overlay_parent",
                    overlay_result["id"],
                    exp_start,
                    f"{overlay_result['id']}: parent is {act_parent_id}, expected {exp_parent_id}",
                    expected_frame=frac_json(exp_start),
                    expected_timecode=display_tc(exp_start),
                )
            if not checks["relative_offset"] or not checks["absolute_start"]:
                if act_relative is not None and exp_relative is not None:
                    delta = act_relative - exp_relative
                    act_tc = display_tc(act_relative)
                    exp_tc_text = display_tc(exp_relative)
                    abs_text = (
                        f"{frac_json(act_abs)}f ({display_tc(act_abs)})"
                        if act_abs is not None
                        else "unknown"
                    )
                    message = (
                        f"{overlay_result['id']}: parent={act_parent_id}; relative offset "
                        f"{frac_json(act_relative)}f ({act_tc}, {float(act_relative / fps):g}s) vs expected "
                        f"{frac_json(exp_relative)}f ({exp_tc_text}, {float(exp_relative / fps):g}s): "
                        f"{delta_text(delta, fps)}; inferred absolute start {abs_text} vs expected "
                        f"{frac_json(exp_start)}f ({display_tc(exp_start)}). "
                        f"Parent duration={frac_json(act_parent_duration)}f; "
                        f"actual offset within parent duration={act.get('relative_offset_within_parent_duration')}; "
                        f"expected crossed cuts={exp_crossed_cuts}, inferred actual crossed cuts={act_crossed_cuts}."
                    )
                    if overlay_result["delta_matches_parent_source_in"]:
                        message += (
                            f" Delta equals parent {act_parent_id} source in_frame "
                            f"{frac_json(parent_in)}f."
                        )
                    add_finding(
                        "overlay_offset",
                        overlay_result["id"],
                        exp_start,
                        message,
                        expected_frame=frac_json(exp_start),
                        expected_timecode=display_tc(exp_start),
                        actual_frame=frac_json(act_abs),
                        actual_timecode=display_tc(act_abs),
                        actual_relative_offset_frame=frac_json(act_relative),
                        actual_relative_offset_timecode=act_tc,
                        expected_relative_offset_frame=frac_json(exp_relative),
                        expected_relative_offset_timecode=exp_tc_text,
                        delta_frames=frac_json(delta),
                        delta_seconds=frac_json(delta / fps),
                        delta_text=delta_text(delta, fps),
                        parent_id=act_parent_id,
                        parent_duration_frames=frac_json(act_parent_duration),
                        parent_source_in_frames=frac_json(parent_in),
                        delta_matches_parent_source_in=overlay_result["delta_matches_parent_source_in"],
                        expected_crossed_cuts=exp_crossed_cuts,
                        actual_crossed_cuts=act_crossed_cuts,
                    )
            if not checks["duration"]:
                delta = act_duration - exp_duration if act_duration is not None else None
                add_finding(
                    "overlay_duration",
                    overlay_result["id"],
                    exp_start,
                    f"{overlay_result['id']}: duration {frac_json(act_duration)}f vs expected "
                    f"{frac_json(exp_duration)}f"
                    + (f" ({delta_text(delta, fps)})" if delta is not None else ""),
                    expected_frame=frac_json(exp_start),
                    expected_timecode=display_tc(exp_start),
                    delta_frames=frac_json(delta),
                )
            if not checks["source_start"]:
                delta = (
                    act_source_start - exp_source_start if act_source_start is not None else None
                )
                add_finding(
                    "overlay_source_start",
                    overlay_result["id"],
                    exp_start,
                    f"{overlay_result['id']}: source start {frac_json(act_source_start)}f vs expected "
                    f"{frac_json(exp_source_start)}f"
                    + (f" ({delta_text(delta, fps)})" if delta is not None else ""),
                    expected_frame=frac_json(exp_start),
                    expected_timecode=display_tc(exp_start),
                    delta_frames=frac_json(delta),
                )
            if not checks["lane"]:
                add_finding(
                    "overlay_lane",
                    overlay_result["id"],
                    exp_start,
                    f"{overlay_result['id']}: lane={act_lane}, expected {exp_lane}",
                    expected_frame=frac_json(exp_start),
                    expected_timecode=display_tc(exp_start),
                )
            if not checks["muted"]:
                add_finding(
                    "overlay_muted",
                    overlay_result["id"],
                    exp_start,
                    f"{overlay_result['id']}: muted={act_muted} (adjust-volume={act.get('adjust_volume_raw')!r}), "
                    f"expected {exp_muted}",
                    expected_frame=frac_json(exp_start),
                    expected_timecode=display_tc(exp_start),
                )
            if not checks["resource"]:
                add_finding(
                    "overlay_resource",
                    overlay_result["id"],
                    exp_start,
                    f"{overlay_result['id']}: resource ref {act_ref!r} ({act.get('resource_name')!r}) "
                    f"does not match expected asset {exp_asset_id!r} ref {exp_resource_ref!r}",
                    expected_frame=frac_json(exp_start),
                    expected_timecode=display_tc(exp_start),
                )
        overlay_result["unexpected_count"] = len(extra_overlays)
        for extra_number, extra in enumerate(extra_overlays, 1):
            extra_abs = extra.get("_inferred_abs_frames")
            sort_frame = extra_abs if extra_abs is not None else Fraction(0)
            extra_id = f"overlay_unexpected_{extra_number}"
            add_finding(
                "overlay_unexpected",
                extra_id,
                sort_frame,
                f"unexpected connected positive-lane asset-clip {extra_id}: parent={extra.get('parent_id')} "
                f"lane={extra.get('lane')} ref={extra.get('ref')!r} ({extra.get('resource_name')!r}), "
                f"relative offset={extra.get('offset_frames')}f ({extra.get('offset_timecode')}), "
                f"inferred absolute start={frac_json(extra_abs)}f ({extra.get('inferred_absolute_start_timecode')}), "
                f"duration={extra.get('duration_frames')}f, source start={extra.get('start_frames')}f; "
                f"no corresponding expected overlay",
                expected_frame=None,
                expected_timecode=None,
                actual_frame=frac_json(extra_abs),
                actual_timecode=display_tc(extra_abs),
                parent_id=extra.get("parent_id"),
                lane=extra.get("lane"),
                resource=extra.get("resource_name"),
                ref=extra.get("ref"),
                relative_offset_frames=extra.get("offset_frames"),
                relative_offset_timecode=extra.get("offset_timecode"),
                duration_frames=extra.get("duration_frames"),
                source_start_frame=extra.get("start_frames"),
            )
        result["checks"]["overlay"] = overlay_result
    else:
        result["checks"]["overlay"] = None

    # Captions -> title elements, compared in document order and by text/timing.
    actual_titles = structure.get("connected", {}).get("titles", [])
    expected_audio_list = expected_audio
    caption_results = []
    captions_ok = len(actual_titles) == len(expected_captions)
    for index in range(max(len(actual_titles), len(expected_captions))):
        exp = expected_captions[index] if index < len(expected_captions) else None
        act = actual_titles[index] if index < len(actual_titles) else None
        if exp is None:
            captions_ok = False
            extra_start = frames_of(act.get("offset")) if act else Fraction(0)
            add_finding(
                "caption_unexpected",
                act.get("label", f"cap{index + 1}") if act else f"cap{index + 1}",
                extra_start if extra_start is not None else 0,
                f"unexpected extra <title> {act.get('label') if act else ''}",
                actual_frame=frac_json(extra_start),
            )
            caption_results.append({"id": f"cap{index + 1}", "ok": False, "extra": True})
            continue
        exp_id = exp.get("id", f"cap{index + 1}")
        exp_start_int = int(exp["timeline"][0])
        exp_end_int = int(exp["timeline"][1])
        exp_start = Fraction(exp_start_int)
        exp_duration = Fraction(exp_end_int - exp_start_int)
        exp_text = exp["text"]
        exp_parent_idx = expected_parent_index(expected_clips, exp_start_int)
        if exp_parent_idx is not None:
            exp_parent_id = expected_clips[exp_parent_idx].get("id", f"c{exp_parent_idx + 1}")
            exp_parent_start = Fraction(expected_clips[exp_parent_idx]["timeline"][0])
            exp_relative = exp_start - exp_parent_start
        else:
            exp_parent_id = None
            exp_parent_start = None
            exp_relative = None
        item = {
            "id": exp_id,
            "ok": False,
            "expected": {
                "parent_id": exp_parent_id,
                "parent_timeline_start_frame": frac_json(exp_parent_start),
                "relative_offset_frames": frac_json(exp_relative),
                "relative_offset_timecode": display_tc(exp_relative),
                "absolute_timeline_start_frame": frac_json(exp_start),
                "absolute_timeline_timecode": display_tc(exp_start),
                "duration_frames": frac_json(exp_duration),
                "duration_timecode": display_tc(exp_duration),
                "text": exp_text,
            },
            "actual": None,
            "checks": {},
            "deltas": {},
            "parent_source_in_frames": None,
            "delta_matches_parent_source_in": None,
        }
        if act is None:
            captions_ok = False
            add_finding(
                "caption_missing",
                exp_id,
                exp_start,
                f"{exp_id}: missing connected <title>; expected absolute start {frac_json(exp_start)}f "
                f"({display_tc(exp_start)}), duration {frac_json(exp_duration)}f, text={exp_text!r}",
                expected_frame=frac_json(exp_start),
                expected_timecode=display_tc(exp_start),
            )
            caption_results.append(item)
            continue
        act_parent_index = act.get("parent_index")
        act_parent_idx0 = act_parent_index - 1 if act_parent_index else None
        act_parent_id = act.get("parent_id")
        act_parent_start = (
            frames_of(actual_clips[act_parent_idx0].get("offset"))
            if act_parent_idx0 is not None and act_parent_idx0 < len(actual_clips)
            else None
        )
        act_parent_duration = (
            frames_of(actual_clips[act_parent_idx0].get("duration"))
            if act_parent_idx0 is not None and act_parent_idx0 < len(actual_clips)
            else None
        )
        act_relative = frames_of(act.get("offset"))
        act_duration = frames_of(act.get("duration"))
        act_abs = act.get("_inferred_abs_frames")
        act_text = act.get("text")
        act_lane = act.get("lane")
        item["actual"] = {
            "parent_id": act_parent_id,
            "parent_timeline_start_frame": frac_json(act_parent_start),
            "parent_timeline_start_timecode": display_tc(act_parent_start),
            "parent_duration_frames": frac_json(act_parent_duration),
            "relative_offset_frames": frac_json(act_relative),
            "relative_offset_timecode": display_tc(act_relative),
            "inferred_absolute_start_frame": frac_json(act_abs),
            "inferred_absolute_start_timecode": display_tc(act_abs),
            "duration_frames": frac_json(act_duration),
            "duration_timecode": display_tc(act_duration),
            "text": act_text,
            "lane": act_lane,
            "ref": act.get("ref"),
            "resource_name": act.get("resource_name"),
            "style_refs": act.get("style_refs"),
            "style_defs": act.get("style_defs"),
            "style_refs_resolved": act.get("style_refs_resolved"),
            "relative_offset_within_parent_duration": act.get("relative_offset_within_parent_duration"),
        }
        checks = {
            "parent": act_parent_id == exp_parent_id,
            "relative_offset": act_relative == exp_relative,
            "absolute_start": act_abs == exp_start,
            "duration": act_duration == exp_duration,
            "text": act_text == exp_text,
            "lane_positive": isinstance(act_lane, int) and act_lane > 0,
        }
        item["checks"] = checks
        if act_relative is not None and exp_relative is not None:
            item["deltas"]["relative_offset_frames"] = frac_json(act_relative - exp_relative)
        if act_abs is not None:
            item["deltas"]["absolute_start_frames"] = frac_json(act_abs - exp_start)
        if act_duration is not None:
            item["deltas"]["duration_frames"] = frac_json(act_duration - exp_duration)
        parent_in = actual_parent_source_in(act_parent_idx0)
        item["parent_source_in_frames"] = frac_json(parent_in)
        if act_relative is not None and exp_relative is not None and parent_in is not None:
            item["delta_matches_parent_source_in"] = (
                act_relative - exp_relative == parent_in and parent_in != 0
            )
        item["ok"] = all(checks.values())
        if not checks["parent"]:
            captions_ok = False
            add_finding(
                "caption_parent",
                exp_id,
                exp_start,
                f"{exp_id}: parent is {act_parent_id}, expected {exp_parent_id}",
                expected_frame=frac_json(exp_start),
                expected_timecode=display_tc(exp_start),
            )
        if not checks["relative_offset"] or not checks["absolute_start"]:
            captions_ok = False
            if act_relative is not None and exp_relative is not None:
                delta = act_relative - exp_relative
                message = (
                    f"{exp_id}: title parent={act_parent_id}; relative offset "
                    f"{frac_json(act_relative)}f ({display_tc(act_relative)}, "
                    f"{float(act_relative / fps):g}s) vs expected {frac_json(exp_relative)}f "
                    f"({display_tc(exp_relative)}, {float(exp_relative / fps):g}s): "
                    f"{delta_text(delta, fps)}; inferred absolute start "
                    f"{frac_json(act_abs)}f ({display_tc(act_abs)}) vs expected "
                    f"{frac_json(exp_start)}f ({display_tc(exp_start)}). "
                    f"Duration={frac_json(act_duration)}f (expected {frac_json(exp_duration)}f), "
                    f"text match={checks['text']}."
                )
                if item["delta_matches_parent_source_in"]:
                    message += (
                        f" Delta equals parent {act_parent_id} source in_frame "
                        f"{frac_json(parent_in)}f."
                    )
                add_finding(
                    "caption_offset",
                    exp_id,
                    exp_start,
                    message,
                    expected_frame=frac_json(exp_start),
                    expected_timecode=display_tc(exp_start),
                    actual_frame=frac_json(act_abs),
                    actual_timecode=display_tc(act_abs),
                    actual_relative_offset_frame=frac_json(act_relative),
                    actual_relative_offset_timecode=display_tc(act_relative),
                    expected_relative_offset_frame=frac_json(exp_relative),
                    expected_relative_offset_timecode=display_tc(exp_relative),
                    delta_frames=frac_json(delta),
                    delta_seconds=frac_json(delta / fps),
                    delta_text=delta_text(delta, fps),
                    parent_id=act_parent_id,
                    parent_source_in_frames=frac_json(parent_in),
                    delta_matches_parent_source_in=item["delta_matches_parent_source_in"],
                )
        if not checks["duration"]:
            captions_ok = False
            delta = act_duration - exp_duration if act_duration is not None else None
            add_finding(
                "caption_duration",
                exp_id,
                exp_start,
                f"{exp_id}: duration {frac_json(act_duration)}f vs expected {frac_json(exp_duration)}f"
                + (f" ({delta_text(delta, fps)})" if delta is not None else ""),
                expected_frame=frac_json(exp_start),
                expected_timecode=display_tc(exp_start),
                delta_frames=frac_json(delta),
            )
        if not checks["text"]:
            captions_ok = False
            add_finding(
                "caption_text",
                exp_id,
                exp_start,
                f"{exp_id}: text {act_text!r} vs expected {exp_text!r}",
                expected_frame=frac_json(exp_start),
                expected_timecode=display_tc(exp_start),
            )
        if not checks["lane_positive"]:
            captions_ok = False
            add_finding(
                "caption_lane",
                exp_id,
                exp_start,
                f"{exp_id}: title lane={act_lane!r} is not a positive connected lane",
                expected_frame=frac_json(exp_start),
                expected_timecode=display_tc(exp_start),
            )
        caption_results.append(item)
    result["checks"]["captions"] = {
        "ok": captions_ok,
        "items": caption_results,
        "matched": sum(1 for item in caption_results if item.get("ok")),
        "total": len(expected_captions),
    }

    # Audio music1 (first negative-lane connected asset-clip).
    actual_audio = structure.get("connected", {}).get("audio", [])
    if expected_audio_list:
        exp = expected_audio_list[0]
        exp_id = exp.get("id", "music1")
        exp_start_int = int(exp["timeline"][0])
        exp_end_int = int(exp["timeline"][1])
        exp_start = Fraction(exp_start_int)
        exp_duration = Fraction(exp_end_int - exp_start_int)
        exp_source_start = Fraction(exp["source"][0])
        exp_gain = float(exp.get("gain_db", 0.0))
        exp_parent_idx = expected_parent_index(expected_clips, exp_start_int)
        if exp_parent_idx is not None:
            exp_parent_id = expected_clips[exp_parent_idx].get("id", f"c{exp_parent_idx + 1}")
            exp_parent_start = Fraction(expected_clips[exp_parent_idx]["timeline"][0])
            exp_relative = exp_start - exp_parent_start
        else:
            exp_parent_id = None
            exp_parent_start = None
            exp_relative = None
        exp_lane = -1  # first independent negative lane in T01 expected fixture
        audio_result = {
            "id": exp_id,
            "ok": False,
            "expected": {
                "parent_id": exp_parent_id,
                "parent_timeline_start_frame": frac_json(exp_parent_start),
                "relative_offset_frames": frac_json(exp_relative),
                "relative_offset_timecode": display_tc(exp_relative),
                "absolute_timeline_start_frame": frac_json(exp_start),
                "absolute_timeline_timecode": display_tc(exp_start),
                "duration_frames": frac_json(exp_duration),
                "duration_timecode": display_tc(exp_duration),
                "source_start_frame": frac_json(exp_source_start),
                "source_start_ms": frac_json(exp_source_start * 1000 / fps),
                "gain_db": exp_gain,
                "lane": exp_lane,
                "asset_id": exp.get("asset_id"),
                "independent": exp.get("independent"),
                "role": exp.get("role"),
            },
            "actual": None,
            "checks": {},
            "deltas": {},
            "parent_source_in_frames": None,
            "delta_matches_parent_source_in": None,
        }
        extra_audio = list(actual_audio)
        selected_audio = None
        if actual_audio:
            def audio_identity_ok(act):
                resource_name = act.get("resource_name")
                stem = Path(resource_name).stem if resource_name else None
                return (
                    act.get("parent_id") == exp_parent_id
                    and act.get("parent_index")
                    == (exp_parent_idx + 1 if exp_parent_idx is not None else None)
                    and stem == exp.get("asset_id")
                    and act.get("lane") == exp_lane
                )

            def audio_candidate_key(indexed_act):
                act_index, act = indexed_act
                rel = frames_of(act.get("offset"))
                distance = (
                    abs(rel - exp_relative)
                    if rel is not None and exp_relative is not None
                    else Fraction(10 ** 9)
                )
                act_gain_cmp = act.get("adjust_volume_db")
                stable_matches = sum(
                    bool(value)
                    for value in (
                        frames_of(act.get("duration")) == exp_duration,
                        frames_of(act.get("start")) == exp_source_start,
                        act_gain_cmp is not None
                        and abs(float(act_gain_cmp) - exp_gain) < 1e-6,
                    )
                )
                return (stable_matches, -distance, -act_index)

            eligible_audio = [
                pair for pair in enumerate(actual_audio) if audio_identity_ok(pair[1])
            ]
            if eligible_audio:
                ranked_audio = sorted(
                    eligible_audio, key=audio_candidate_key, reverse=True
                )
                selected_audio_index, selected_audio = ranked_audio[0]
                extra_audio = [
                    item
                    for idx, item in enumerate(actual_audio)
                    if idx != selected_audio_index
                ]
        if selected_audio is None:
            add_finding(
                "audio_missing",
                exp_id,
                exp_start,
                f"{exp_id}: no connected negative-lane asset-clip emitted; expected parent "
                f"{exp_parent_id} relative offset {frac_json(exp_relative)}f ({display_tc(exp_relative)})",
                expected_frame=frac_json(exp_start),
                expected_timecode=display_tc(exp_start),
            )
        else:
            act = selected_audio
            act_parent_index = act.get("parent_index")
            act_parent_idx0 = act_parent_index - 1 if act_parent_index else None
            act_parent_id = act.get("parent_id")
            act_parent_start = (
                frames_of(actual_clips[act_parent_idx0].get("offset"))
                if act_parent_idx0 is not None and act_parent_idx0 < len(actual_clips)
                else None
            )
            act_parent_duration = (
                frames_of(actual_clips[act_parent_idx0].get("duration"))
                if act_parent_idx0 is not None and act_parent_idx0 < len(actual_clips)
                else None
            )
            act_relative = frames_of(act.get("offset"))
            act_duration = frames_of(act.get("duration"))
            act_abs = act.get("_inferred_abs_frames")
            act_source_start = frames_of(act.get("start"))
            act_source_start_ms = act_source_start * 1000 / fps if act_source_start is not None else None
            act_gain = act.get("adjust_volume_db")
            act_lane = act.get("lane")
            resource_name = act.get("resource_name")
            name_stem = Path(resource_name).stem if resource_name else None
            audio_result["actual"] = {
                "parent_id": act_parent_id,
                "parent_timeline_start_frame": frac_json(act_parent_start),
                "parent_timeline_start_timecode": display_tc(act_parent_start),
                "parent_duration_frames": frac_json(act_parent_duration),
                "relative_offset_frames": frac_json(act_relative),
                "relative_offset_timecode": display_tc(act_relative),
                "inferred_absolute_start_frame": frac_json(act_abs),
                "inferred_absolute_start_timecode": display_tc(act_abs),
                "duration_frames": frac_json(act_duration),
                "duration_timecode": display_tc(act_duration),
                "source_start_frames": frac_json(act_source_start),
                "source_start_ms": frac_json(act_source_start_ms),
                "gain_db": act_gain,
                "adjust_volume_raw": act.get("adjust_volume_raw"),
                "lane": act_lane,
                "resource": resource_name,
                "ref": act.get("ref"),
                "resource_has_audio": act.get("resource_has_audio"),
                "resource_has_video": act.get("resource_has_video"),
                "resource_name_stem_matches_expected_asset_id": (
                    name_stem == exp.get("asset_id") if name_stem is not None else None
                ),
            }
            checks = {
                "parent": act_parent_id == exp_parent_id,
                "relative_offset": act_relative == exp_relative,
                "absolute_start": act_abs == exp_start,
                "duration": act_duration == exp_duration,
                "source_start": act_source_start == exp_source_start,
                "gain_db": act_gain is not None and abs(float(act_gain) - exp_gain) < 1e-6,
                "lane": act_lane == exp_lane,
                "resource": (
                    name_stem == exp.get("asset_id")
                    and act.get("resource_tag") == "asset"
                    and act.get("resource_has_audio") == "1"
                ),
            }
            audio_result["checks"] = checks
            if act_relative is not None and exp_relative is not None:
                audio_result["deltas"]["relative_offset_frames"] = frac_json(act_relative - exp_relative)
            if act_abs is not None:
                audio_result["deltas"]["absolute_start_frames"] = frac_json(act_abs - exp_start)
            if act_duration is not None:
                audio_result["deltas"]["duration_frames"] = frac_json(act_duration - exp_duration)
            parent_in = actual_parent_source_in(act_parent_idx0)
            audio_result["parent_source_in_frames"] = frac_json(parent_in)
            if act_relative is not None and exp_relative is not None and parent_in is not None:
                audio_result["delta_matches_parent_source_in"] = (
                    act_relative - exp_relative == parent_in and parent_in != 0
                )
            audio_result["ok"] = all(checks.values())
            if not checks["parent"]:
                add_finding(
                    "audio_parent",
                    exp_id,
                    exp_start,
                    f"{exp_id}: parent is {act_parent_id}, expected {exp_parent_id}",
                    expected_frame=frac_json(exp_start),
                    expected_timecode=display_tc(exp_start),
                )
            if not checks["relative_offset"] or not checks["absolute_start"]:
                if act_relative is not None and exp_relative is not None:
                    delta = act_relative - exp_relative
                    message = (
                        f"{exp_id}: connected audio parent={act_parent_id}, lane={act_lane}; "
                        f"relative offset {frac_json(act_relative)}f ({display_tc(act_relative)}, "
                        f"{float(act_relative / fps):g}s) vs expected {frac_json(exp_relative)}f "
                        f"({display_tc(exp_relative)}, {float(exp_relative / fps):g}s): "
                        f"{delta_text(delta, fps)}; inferred absolute start {frac_json(act_abs)}f "
                        f"({display_tc(act_abs)}) vs expected {frac_json(exp_start)}f "
                        f"({display_tc(exp_start)}). XML offset raw="
                        f"{act.get('offset', {}).get('raw') if act.get('offset') else None!r}; "
                        f"duration={frac_json(act_duration)}f, source start="
                        f"{frac_json(act_source_start_ms)}ms, gain={act_gain}dB, lane={act_lane}."
                    )
                    if audio_result["delta_matches_parent_source_in"]:
                        message += (
                            f" Delta equals parent {act_parent_id} source in_frame "
                            f"{frac_json(parent_in)}f."
                        )
                    add_finding(
                        "audio_offset",
                        exp_id,
                        exp_start,
                        message,
                        expected_frame=frac_json(exp_start),
                        expected_timecode=display_tc(exp_start),
                        actual_frame=frac_json(act_abs),
                        actual_timecode=display_tc(act_abs),
                        actual_relative_offset_frame=frac_json(act_relative),
                        actual_relative_offset_timecode=display_tc(act_relative),
                        expected_relative_offset_frame=frac_json(exp_relative),
                        expected_relative_offset_timecode=display_tc(exp_relative),
                        delta_frames=frac_json(delta),
                        delta_seconds=frac_json(delta / fps),
                        delta_text=delta_text(delta, fps),
                        parent_id=act_parent_id,
                        parent_source_in_frames=frac_json(parent_in),
                        delta_matches_parent_source_in=audio_result["delta_matches_parent_source_in"],
                    )
            if not checks["duration"]:
                delta = act_duration - exp_duration if act_duration is not None else None
                add_finding(
                    "audio_duration",
                    exp_id,
                    exp_start,
                    f"{exp_id}: duration {frac_json(act_duration)}f vs expected {frac_json(exp_duration)}f"
                    + (f" ({delta_text(delta, fps)})" if delta is not None else ""),
                    expected_frame=frac_json(exp_start),
                    expected_timecode=display_tc(exp_start),
                    delta_frames=frac_json(delta),
                )
            if not checks["source_start"]:
                delta = act_source_start - exp_source_start if act_source_start is not None else None
                add_finding(
                    "audio_source_start",
                    exp_id,
                    exp_start,
                    f"{exp_id}: source start {frac_json(act_source_start_ms)}ms vs expected "
                    f"{frac_json(exp_source_start * 1000 / fps)}ms",
                    expected_frame=frac_json(exp_start),
                    expected_timecode=display_tc(exp_start),
                )
            if not checks["gain_db"]:
                add_finding(
                    "audio_gain",
                    exp_id,
                    exp_start,
                    f"{exp_id}: gain {act_gain}dB (adjust-volume raw={act.get('adjust_volume_raw')!r}) "
                    f"vs expected {exp_gain}dB",
                    expected_frame=frac_json(exp_start),
                    expected_timecode=display_tc(exp_start),
                )
            if not checks["lane"]:
                add_finding(
                    "audio_lane",
                    exp_id,
                    exp_start,
                    f"{exp_id}: lane={act_lane}, expected {exp_lane}",
                    expected_frame=frac_json(exp_start),
                    expected_timecode=display_tc(exp_start),
                )
            if not checks["resource"]:
                add_finding(
                    "audio_resource",
                    exp_id,
                    exp_start,
                    f"{exp_id}: resource {resource_name!r} (ref={act.get('ref')!r}, tag="
                    f"{act.get('resource_tag')!r}, hasAudio={act.get('resource_has_audio')!r}) "
                    f"does not match expected asset id {exp.get('asset_id')!r}",
                    expected_frame=frac_json(exp_start),
                    expected_timecode=display_tc(exp_start),
                )
        audio_result["unexpected_count"] = len(extra_audio)
        for extra_number, extra in enumerate(extra_audio, 1):
            extra_abs = extra.get("_inferred_abs_frames")
            sort_frame = extra_abs if extra_abs is not None else Fraction(0)
            extra_id = f"audio_unexpected_{extra_number}"
            add_finding(
                "audio_unexpected",
                extra_id,
                sort_frame,
                f"unexpected connected negative-lane asset-clip {extra_id}: parent={extra.get('parent_id')} "
                f"lane={extra.get('lane')} ref={extra.get('ref')!r} ({extra.get('resource_name')!r}), "
                f"relative offset={extra.get('offset_frames')}f ({extra.get('offset_timecode')}), "
                f"inferred absolute start={frac_json(extra_abs)}f ({extra.get('inferred_absolute_start_timecode')}), "
                f"duration={extra.get('duration_frames')}f, source start={extra.get('start_frames')}f; "
                f"no corresponding expected audio cue",
                expected_frame=None,
                expected_timecode=None,
                actual_frame=frac_json(extra_abs),
                actual_timecode=display_tc(extra_abs),
                parent_id=extra.get("parent_id"),
                lane=extra.get("lane"),
                resource=extra.get("resource_name"),
                ref=extra.get("ref"),
                relative_offset_frames=extra.get("offset_frames"),
                relative_offset_timecode=extra.get("offset_timecode"),
                duration_frames=extra.get("duration_frames"),
                source_start_frame=extra.get("start_frames"),
            )
        result["checks"]["audio"] = audio_result
    else:
        result["checks"]["audio"] = None

    # Markers: context-aware match (parent clip/offset/asset, local start ->
    # timeline/source position, timeline sample, value/name). An arbitrary
    # <marker start> with the right frame is not enough.
    actual_marker_info = structure.get("markers", [])
    marker_items = []
    markers_ok = True
    used_marker_indexes = set()
    associated_marker_indexes = set()

    def actual_marker_summary(info):
        return {
            "path": info.get("path"),
            "parent_tag": info.get("element_parent_tag"),
            "parent_id": info.get("parent_id"),
            "parent_ref": info.get("parent_ref"),
            "parent_resource": info.get("parent_resource_name"),
            "parent_offset_frames": info.get("parent_offset_frames"),
            "parent_offset_timecode": info.get("parent_offset_timecode"),
            "start_raw": info.get("start_raw"),
            "start_error": info.get("start_error"),
            "local_start_frames": info.get("local_start_frames"),
            "local_start_timecode": info.get("local_start_timecode"),
            "timeline_frame": info.get("timeline_frame"),
            "timeline_timecode": info.get("timeline_timecode"),
            "source_frame": info.get("source_frame"),
            "source_timecode": info.get("source_timecode"),
            "derived_sample": info.get("derived_sample"),
            "value": info.get("value"),
            "note": info.get("note"),
        }

    def marker_context_checks(info, expected_marker, expected_parent_index, expected_parent_start,
                              expected_timeline, expected_source, expected_sample, expected_asset_id):
        candidate_parent_idx0 = (
            info.get("parent_index") - 1 if info.get("parent_index") is not None else None
        )
        candidate_parent_duration = (
            actual_clips[candidate_parent_idx0].get("_duration_frames")
            if candidate_parent_idx0 is not None
            and 0 <= candidate_parent_idx0 < len(actual_clips)
            else None
        )
        local = info.get("_local_start_frames")
        timeline = info.get("_timeline_frames")
        source = info.get("_source_frames")
        derived_sample = info.get("_derived_sample")
        expected_parent_offset_ok = False
        if info.get("parent_offset_frames") is not None and expected_parent_start is not None:
            expected_parent_offset_ok = Fraction(info["parent_offset_frames"]) == expected_parent_start
        expected_refs = set(expected_asset_refs.get(expected_asset_id, []))
        expected_parent_id = (
            expected_clips[expected_parent_index].get("id", f"c{expected_parent_index + 1}")
            if expected_parent_index is not None
            else None
        )
        return {
            "parent_clip": (
                expected_parent_index is not None
                and info.get("parent_index") == expected_parent_index + 1
                and info.get("parent_id") == expected_parent_id
            ),
            "parent_offset": expected_parent_offset_ok,
            "parent_asset": bool(expected_refs) and info.get("parent_ref") in expected_refs,
            "start_valid": local is not None,
            "within_parent_duration": (
                local is not None
                and local >= 0
                and (candidate_parent_duration is None or local < candidate_parent_duration)
            ),
            "timeline_position": timeline is not None and timeline == expected_timeline,
            "source_frame": source is not None and source == expected_source,
            "derived_sample": (
                derived_sample is not None
                and expected_sample is not None
                and derived_sample == expected_sample
            ),
            "value_name": info.get("value") == expected_marker.get("id"),
        }

    for marker in expected_markers:
        marker_id = marker.get("id", "marker")
        marker_frame_int = int(marker["frame"])
        marker_frame = Fraction(marker_frame_int)
        exp_tc = display_tc(marker_frame)
        exp_asset_id = marker.get("asset_id")
        exp_source_frame = (
            Fraction(marker["source_frame"]) if marker.get("source_frame") is not None else None
        )
        exp_sample = Fraction(marker["sample"]) if marker.get("sample") is not None else None
        exp_parent_idx = expected_parent_index(expected_clips, marker_frame_int)
        exp_parent_id = (
            expected_clips[exp_parent_idx].get("id", f"c{exp_parent_idx + 1}")
            if exp_parent_idx is not None
            else None
        )
        exp_parent_start = (
            Fraction(expected_clips[exp_parent_idx]["timeline"][0])
            if exp_parent_idx is not None
            else None
        )
        expected_refs = expected_asset_refs.get(exp_asset_id, [])
        marker_item = {
            "id": marker_id,
            "expected_frame": marker_frame_int,
            "expected_timecode": exp_tc,
            "expected": {
                "timeline_frame": marker_frame_int,
                "timeline_timecode": exp_tc,
                "parent_id": exp_parent_id,
                "parent_offset_frames": frac_json(exp_parent_start),
                "parent_offset_timecode": display_tc(exp_parent_start),
                "asset_id": exp_asset_id,
                "expected_resource_refs": expected_refs,
                "source_frame": marker.get("source_frame"),
                "sample": marker.get("sample"),
                "value_name": marker_id,
            },
            "matched": False,
            "actual": None,
        }
        matched_index = None
        candidate_entries = []
        for actual_index, actual_marker in enumerate(actual_marker_info):
            checks = marker_context_checks(
                actual_marker,
                marker,
                exp_parent_idx,
                exp_parent_start,
                marker_frame,
                exp_source_frame,
                exp_sample,
                exp_asset_id,
            )
            if all(checks.values()):
                matched_index = actual_index
                marker_item["matched"] = True
                marker_item["actual"] = actual_marker_summary(actual_marker)
                marker_item["actual"]["checks"] = checks
                used_marker_indexes.add(actual_index)
                break
            candidate_entries.append((actual_index, actual_marker, checks))
        if matched_index is not None:
            marker_items.append(marker_item)
            continue

        markers_ok = False
        near_entries = []
        context_keys = (
            "parent_clip",
            "parent_offset",
            "parent_asset",
            "start_valid",
            "within_parent_duration",
            "timeline_position",
            "source_frame",
            "derived_sample",
        )
        for actual_index, actual_marker, checks in candidate_entries:
            context_ok = all(checks[key] for key in context_keys)
            if checks["value_name"] or context_ok:
                near_entries.append((actual_index, actual_marker, checks))
        if near_entries:
            best = max(
                near_entries,
                key=lambda entry: (sum(bool(v) for v in entry[2].values()), -entry[0]),
            )
            best_index, best_marker, best_checks = best
            for actual_index, _actual_marker, _checks in near_entries:
                associated_marker_indexes.add(actual_index)
            failed_checks = [key for key, passed in best_checks.items() if not passed]
            actual_summary = actual_marker_summary(best_marker)
            actual_summary["checks"] = best_checks
            marker_item["actual"] = actual_summary
            marker_item["failed_checks"] = failed_checks
            add_finding(
                "marker_mismatch",
                marker_id,
                marker_frame,
                f"marker {marker_id} context/value mismatch at expected timeline frame "
                f"{marker_frame_int} ({exp_tc}): actual parent={best_marker.get('parent_id')} "
                f"(asset={best_marker.get('parent_resource_name')!r}, offset="
                f"{best_marker.get('parent_offset_frames')}f), local start="
                f"{best_marker.get('local_start_frames')}f -> timeline="
                f"{best_marker.get('timeline_frame')}f, source={best_marker.get('source_frame')}f, "
                f"sample={best_marker.get('derived_sample')}, value={best_marker.get('value')!r}; "
                f"expected parent {exp_parent_id} (asset {exp_asset_id!r}, offset="
                f"{frac_json(exp_parent_start)}f), source={marker.get('source_frame')}f, "
                f"sample={marker.get('sample')}, value={marker_id!r}; failed checks={failed_checks}.",
                expected_frame=marker_frame_int,
                expected_timecode=exp_tc,
                actual_frame=best_marker.get("timeline_frame"),
                actual_timecode=best_marker.get("timeline_timecode"),
                failed_checks=failed_checks,
                actual_marker=actual_summary,
            )
            marker_items.append(marker_item)
            continue

        add_finding(
            "marker_missing",
            marker_id,
            marker_frame,
            f"marker {marker_id} (expected timeline frame {marker_frame_int}, {exp_tc}; "
            f"parent {exp_parent_id} offset {frac_json(exp_parent_start)}f; asset {exp_asset_id}; "
            f"source frame {marker.get('source_frame')}; sample {marker.get('sample')}; "
            f"value {marker_id!r}) is not emitted; XML contains "
            f"{len(actual_marker_info)} <marker> element(s)",
            expected_frame=marker_frame_int,
            expected_timecode=exp_tc,
            actual_frame=None,
            actual_timecode=None,
            source_asset_id=exp_asset_id,
            source_frame=marker.get("source_frame"),
            sample=marker.get("sample"),
        )
        marker_items.append(marker_item)

    unexpected_marker_count = 0
    for actual_index, actual_marker in enumerate(actual_marker_info):
        if actual_index in used_marker_indexes or actual_index in associated_marker_indexes:
            continue
        markers_ok = False
        unexpected_marker_count += 1
        actual_timeline = actual_marker.get("_timeline_frames")
        if actual_timeline is None:
            actual_timeline = Fraction(0)
        actual_id = f"marker_unexpected_{unexpected_marker_count}"
        add_finding(
            "marker_unexpected",
            actual_id,
            actual_timeline,
            f"unexpected <marker> value={actual_marker.get('value')!r} in parent "
            f"{actual_marker.get('parent_id')} ({actual_marker.get('parent_resource_name')!r}); "
            f"local start={actual_marker.get('local_start_frames')}f -> timeline="
            f"{frac_json(actual_timeline)}f ({display_tc(actual_timeline)}), source="
            f"{actual_marker.get('source_frame')}f, sample={actual_marker.get('derived_sample')}; "
            f"no expected marker context matches",
            expected_frame=None,
            expected_timecode=None,
            actual_frame=frac_json(actual_timeline),
            actual_timecode=display_tc(actual_timeline),
            actual_marker=actual_marker_summary(actual_marker),
        )
    result["checks"]["markers"] = {
        "ok": markers_ok,
        "expected": len(expected_markers),
        "actual": len(actual_marker_info),
        "items": marker_items,
        "unexpected_count": unexpected_marker_count,
        "actual_marker_elements": [actual_marker_summary(m) for m in actual_marker_info],
    }

    findings.sort(key=lambda f: (f["_sort_fraction"], f["kind"], str(f["id"])))
    result["findings"] = findings
    result["pass"] = len(findings) == 0
    return result


# ---------------------------------------------------------------------------
# DTD validation via xmllint


def choose_dtd(cli_dtd, env):
    if cli_dtd:
        path = Path(cli_dtd).expanduser()
        return path, "cli", None
    env_value = env.get("FCPXML_DTD")
    if env_value:
        path = Path(env_value).expanduser()
        return path, "env:FCPXML_DTD", None
    candidates = common_dtd_paths()
    for path in candidates:
        if path.is_file():
            return path, "auto_probe", candidates
    return None, "auto_probe", candidates


def xmllint_version(xmllint):
    try:
        proc = subprocess.run(
            [xmllint, "--version"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=10,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    output = ((proc.stdout or "") + "\n" + (proc.stderr or "")).strip().splitlines()
    return output[0] if output else None


def dtd_metadata(dtd_path, source, candidates=None):
    meta = {
        "status": "missing",
        "path": str(dtd_path) if dtd_path is not None else None,
        "source": source,
        "exists": bool(dtd_path is not None and dtd_path.is_file()),
        "sha256": None,
        "size_bytes": None,
        "reason": None,
        "first_error": None,
        "output": [],
        "exit_code": None,
        "command": None,
        "staged_for_xmllint": False,
        "probed_paths": [str(p) for p in candidates] if candidates else None,
    }
    if dtd_path is not None and meta["exists"]:
        try:
            meta["sha256"] = sha256_file(dtd_path)
            meta["size_bytes"] = dtd_path.stat().st_size
        except OSError as exc:
            meta["reason"] = f"cannot read DTD file: {exc}"
    return meta


def run_dtd_validation(input_path: Path, dtd_path: Path, dtd_meta: dict, xmllint: str):
    """Run xmllint read-only. Stage a symlink/copy only when the DTD path has spaces."""
    staged_tmp = None
    run_dtd = dtd_path
    try:
        if any(ch.isspace() for ch in str(dtd_path)):
            staged_tmp = tempfile.TemporaryDirectory(prefix="cutline-fcpxml-dtd-")
            staged_dtd = Path(staged_tmp.name) / "FCPXML.dtd"
            try:
                os.symlink(str(dtd_path.resolve()), str(staged_dtd))
            except OSError:
                shutil.copyfile(str(dtd_path), str(staged_dtd))
            run_dtd = staged_dtd
            dtd_meta["staged_for_xmllint"] = True
        command = [
            xmllint,
            "--nonet",
            "--noout",
            "--dtdvalid",
            str(run_dtd),
            str(input_path),
        ]
        dtd_meta["command"] = command
        try:
            proc = subprocess.run(
                command,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=30,
            )
        except subprocess.TimeoutExpired:
            dtd_meta["status"] = "failed"
            dtd_meta["first_error"] = "xmllint timed out after 30s"
            dtd_meta["output"] = [dtd_meta["first_error"]]
            return dtd_meta
        except OSError as exc:
            dtd_meta["status"] = "tool_missing"
            dtd_meta["reason"] = f"cannot execute xmllint: {exc}"
            return dtd_meta
        lines = [
            line.strip()
            for line in ((proc.stdout or "") + "\n" + (proc.stderr or "")).splitlines()
            if line.strip()
        ]
        dtd_meta["exit_code"] = proc.returncode
        dtd_meta["output"] = lines
        if proc.returncode == 0:
            dtd_meta["status"] = "passed"
            dtd_meta["first_error"] = None
        else:
            dtd_meta["status"] = "failed"
            dtd_meta["first_error"] = lines[0] if lines else f"xmllint exited with status {proc.returncode}"
        return dtd_meta
    finally:
        if staged_tmp is not None:
            staged_tmp.cleanup()


# ---------------------------------------------------------------------------
# Top-level verification flow


def load_expected(expected_arg, no_expected):
    if no_expected:
        return None, None, None
    expected_arg = Path(expected_arg).expanduser() if expected_arg else DEFAULT_EXPECTED
    if not expected_arg.is_file():
        raise ConfigError(
            f"reference fixture not found at {expected_arg}; pass --expected <expected.json> "
            f"or --no-expected to explicitly skip the T01 reference comparison"
        )
    try:
        text = expected_arg.read_text(encoding="utf-8")
        data = json.loads(text)
    except (OSError, json.JSONDecodeError) as exc:
        raise ConfigError(f"cannot read/parse expected fixture {expected_arg}: {exc}")
    if not isinstance(data, dict) or "sequence" not in data:
        raise ConfigError(f"expected fixture {expected_arg} does not look like T01 expected.json")
    return data, str(expected_arg), None


def verify_document(input_path: Path, dtd_arg, expected_arg, no_expected):
    expected, expected_path, expected_warning = load_expected(expected_arg, no_expected)
    if expected is not None:
        seq = expected.get("sequence", {})
        fps = Fraction(int(seq.get("fps_num", 25)), int(seq.get("fps_den", 1)))
        target = seq
    else:
        fps = DEFAULT_FPS
        target = {
            "width": DEFAULT_WIDTH,
            "height": DEFAULT_HEIGHT,
            "fps_num": DEFAULT_FPS.numerator,
            "fps_den": DEFAULT_FPS.denominator,
            "frames": DEFAULT_SEQUENCE_FRAMES,
        }

    report = {
        "tool": {"name": "verify_fcpxml.py", "version": TOOL_VERSION},
        "input": {
            "path": str(input_path),
            "bytes": None,
            "sha256": None,
        },
        "environment": {
            "python": sys.version.split()[0],
            "platform": platform.platform(),
            "xmllint": None,
            "target_fps": f"{fps.numerator}/{fps.denominator}",
            "target_format": {
                "width": target.get("width", DEFAULT_WIDTH),
                "height": target.get("height", DEFAULT_HEIGHT),
                "frameDuration": f"{fps.denominator}/{fps.numerator}s",
            },
        },
        "xml_syntax": {
            "ok": False,
            "error": None,
            "line": None,
            "column": None,
            "root_tag": None,
        },
        "xml_security": {"ok": True, "violations": []},
        "dtd": None,
        "resources": None,
        "media_refs": [],
        "structure": None,
        "reference": {"available": False, "pass": None, "findings": []},
        "errors": [],
        "warnings": [],
        "observations": [],
        "findings": [],
        "summary": {},
    }
    if expected_warning:
        report["warnings"].append(expected_warning)

    # Read input (read-only) and parse XML first.
    try:
        raw = input_path.read_bytes()
    except OSError as exc:
        report["xml_syntax"]["error"] = f"cannot read input file: {exc}"
        report["errors"].append(report["xml_syntax"]["error"])
        report["summary"] = {
            "ok": False,
            "hard_errors": 1,
            "warnings": len(report["warnings"]),
            "reference_findings": 0,
            "dtd_status": "not_run",
            "exit_code": 1,
        }
        return report
    input_hash = sha256_bytes(raw)
    report["input"]["bytes"] = len(raw)
    report["input"]["sha256"] = input_hash

    xmllint = shutil.which("xmllint")
    report["environment"]["xmllint"] = xmllint_version(xmllint) if xmllint else None

    dtd_path, dtd_source, dtd_candidates = choose_dtd(dtd_arg, os.environ)
    dtd_meta = dtd_metadata(dtd_path, dtd_source, dtd_candidates)
    if dtd_path is None:
        dtd_meta["reason"] = (
            "no FCPXMLv1_10.dtd found via --dtd, FCPXML_DTD or common Final Cut Pro paths"
        )
    elif not dtd_path.is_file():
        dtd_meta["reason"] = f"DTD file not found: {dtd_path}"
    report["dtd"] = dtd_meta

    # Reject external SYSTEM/PUBLIC DOCTYPE or ENTITY declarations before any
    # XML parser or xmllint invocation. Normal <!DOCTYPE fcpxml> stays allowed.
    violations = scan_external_xml_references(raw)
    report["xml_security"] = {"ok": not violations, "violations": violations}
    if violations:
        report["xml_syntax"]["ok"] = None
        report["xml_syntax"]["error"] = "external DOCTYPE/ENTITY rejected before parsing"
        for violation in violations:
            report["errors"].append(f"XML external reference rejected before parsing: {violation}")
        dtd_meta["status"] = "not_run"
        dtd_meta["reason"] = "external DOCTYPE/ENTITY rejected before parsing; xmllint not invoked"
        try:
            report["input"]["sha256_after"] = sha256_file(input_path)
        except OSError:
            report["input"]["sha256_after"] = None
        report["summary"] = {
            "ok": False,
            "file_level_ok": False,
            "reference_ok": False,
            "hard_errors": len(report["errors"]),
            "warnings": len(report["warnings"]),
            "reference_findings": 0,
            "dtd_status": dtd_meta["status"],
            "exit_code": 1,
        }
        return report

    root = None
    try:
        root = ET.fromstring(raw)
        report["xml_syntax"]["ok"] = True
        report["xml_syntax"]["root_tag"] = root.tag
    except ET.ParseError as exc:
        report["xml_syntax"]["ok"] = False
        report["xml_syntax"]["error"] = str(exc)
        if getattr(exc, "position", None):
            report["xml_syntax"]["line"], report["xml_syntax"]["column"] = exc.position
        report["errors"].append(
            f"XML syntax error: {exc} (line {report['xml_syntax']['line']}, column {report['xml_syntax']['column']})"
        )

    if root is None:
        dtd_meta["status"] = "not_run"
        dtd_meta["reason"] = "XML syntax invalid; DTD validation skipped"
        report["findings"] = []
        report["summary"] = {
            "ok": False,
            "file_level_ok": False,
            "reference_ok": False,
            "hard_errors": len(report["errors"]),
            "warnings": len(report["warnings"]),
            "reference_findings": 0,
            "dtd_status": dtd_meta["status"],
            "exit_code": 1,
        }
        return report

    # Structure, resources/references/lanes/media URIs.
    walk = walk_tree(root)
    res_info = analyze_resources(root, walk)
    structure, structure_errors, structure_warnings = analyze_structure(
        root, walk, res_info, target, fps
    )
    # Marker elements are collected with full parent-clip/local-start context and
    # consumed by the reference comparison.
    main_by_elem_id = {
        clip.get("_element_id"): clip for clip in structure.get("main_clips", [])
    }
    sample_rate = target.get("sample_rate")
    marker_infos = []
    for elem, path, parent in walk:
        if elem.tag != "marker":
            continue
        parent_clip = main_by_elem_id.get(id(parent)) if parent is not None else None
        raw_start = elem.attrib.get("start")
        start_info = None
        start_error = None
        local_frames = None
        if raw_start is None:
            start_error = "missing start attribute"
        else:
            try:
                start_info = make_time_info(raw_start, fps)
                local_frames = start_info["_frames"]
            except ValueError as exc:
                start_error = f"invalid start {raw_start!r}: {exc}"
        parent_index = parent_clip["index"] if parent_clip else None
        parent_offset = parent_clip.get("_offset_frames") if parent_clip else None
        parent_source_start = parent_clip.get("_start_frames") if parent_clip else None
        parent_duration = parent_clip.get("_duration_frames") if parent_clip else None
        timeline_frames = (
            parent_offset + local_frames
            if parent_offset is not None and local_frames is not None
            else None
        )
        source_frames = (
            parent_source_start + local_frames
            if parent_source_start is not None and local_frames is not None
            else None
        )
        derived_sample = (
            timeline_frames / fps * Fraction(int(sample_rate))
            if timeline_frames is not None and sample_rate is not None
            else None
        )
        marker_infos.append(
            {
                "path": path,
                "element_parent_tag": parent.tag if parent is not None else None,
                "parent_id": parent_clip["id"] if parent_clip else None,
                "parent_index": parent_index,
                "parent_ref": parent_clip.get("ref") if parent_clip else None,
                "parent_resource_name": parent_clip.get("resource_name") if parent_clip else None,
                "parent_offset_frames": frac_json(parent_offset) if parent_offset is not None else None,
                "parent_offset_timecode": format_timecode(parent_offset, fps) if parent_offset is not None else None,
                "parent_source_start_frames": frac_json(parent_source_start) if parent_source_start is not None else None,
                "parent_duration_frames": frac_json(parent_duration) if parent_duration is not None else None,
                "value": elem.attrib.get("value"),
                "note": elem.attrib.get("note"),
                "completed": elem.attrib.get("completed"),
                "duration": elem.attrib.get("duration"),
                "start_raw": raw_start,
                "start": start_info,
                "start_error": start_error,
                "local_start_frames": frac_json(local_frames) if local_frames is not None else None,
                "local_start_timecode": format_timecode(local_frames, fps) if local_frames is not None else None,
                "timeline_frame": frac_json(timeline_frames) if timeline_frames is not None else None,
                "timeline_timecode": format_timecode(timeline_frames, fps) if timeline_frames is not None else None,
                "source_frame": frac_json(source_frames) if source_frames is not None else None,
                "source_timecode": format_timecode(source_frames, fps) if source_frames is not None else None,
                "derived_sample": frac_json(derived_sample) if derived_sample is not None else None,
                "raw_attrs": dict(elem.attrib),
                "_local_start_frames": local_frames,
                "_timeline_frames": timeline_frames,
                "_source_frames": source_frames,
                "_derived_sample": derived_sample,
            }
        )
    structure["markers"] = marker_infos

    report["resources"] = res_info["summary"]
    report["media_refs"] = res_info["media_refs"]
    report["structure"] = structure
    report["observations"].extend(res_info["observations"])

    errors = []
    errors.extend(res_info["errors"])
    errors.extend(structure_errors)
    # Media URI errors are already included in res_info["errors"].
    report["warnings"].extend(res_info["warnings"])
    report["warnings"].extend(structure_warnings)

    # DTD validation is independent of the Python checks above.
    if not dtd_meta.get("exists"):
        dtd_meta["status"] = "missing"
        if not dtd_meta.get("reason"):
            dtd_meta["reason"] = "FCPXMLv1_10.dtd not found"
        errors.append(f"DTD missing: {dtd_meta.get('reason') or 'FCPXMLv1_10.dtd not found'}")
    elif xmllint is None:
        dtd_meta["status"] = "tool_missing"
        dtd_meta["reason"] = "xmllint not found on PATH; DTD validation could not run"
        errors.append(f"DTD validation unavailable: {dtd_meta['reason']}")
    else:
        run_dtd_validation(input_path, dtd_path, dtd_meta, xmllint)
        if dtd_meta["status"] == "tool_missing":
            errors.append(f"DTD validation unavailable: {dtd_meta.get('reason') or 'xmllint not found'}")
        elif dtd_meta["status"] == "failed":
            errors.append(
                "DTD validation failed: "
                + (dtd_meta.get("first_error") or f"xmllint exit {dtd_meta.get('exit_code')}")
            )
        elif dtd_meta["status"] != "passed":
            errors.append(f"DTD validation did not pass: status={dtd_meta['status']}")

    # Reference comparison (optional).
    if expected is not None:
        reference = compare_reference(expected, structure, res_info, fps)
        reference["expected_path"] = expected_path
        report["reference"] = reference
        report["findings"] = reference["findings"]
    else:
        report["reference"] = {
            "available": False,
            "pass": None,
            "expected_path": expected_path,
            "findings": [],
        }
        report["findings"] = []

    # Confirm the input was not modified during the run.
    try:
        after_hash = sha256_file(input_path)
    except OSError:
        after_hash = None
    if after_hash != input_hash:
        errors.append("input FCPXML hash changed during verification (input must remain read-only)")
    report["input"]["sha256_after"] = after_hash

    report["errors"] = errors
    hard_errors = len(errors)
    reference_findings = len(report["findings"])
    if hard_errors:
        exit_code = 1
    elif expected is not None and reference_findings:
        exit_code = 3
    else:
        exit_code = 0
    report["summary"] = {
        "ok": hard_errors == 0 and reference_findings == 0,
        "file_level_ok": hard_errors == 0,
        "reference_ok": expected is None or reference_findings == 0,
        "hard_errors": hard_errors,
        "warnings": len(report["warnings"]),
        "reference_findings": reference_findings,
        "dtd_status": dtd_meta["status"],
        "exit_code": exit_code,
    }
    return report


# ---------------------------------------------------------------------------
# Human-readable output


def render_text(report):
    lines = []
    lines.append("FCPXML independent verification (read-only)")
    input_info = report["input"]
    lines.append(
        f"input: {input_info['path']} "
        f"(bytes={input_info['bytes']}, sha256={input_info['sha256']})"
    )
    env = report["environment"]
    lines.append(
        f"environment: Python {env.get('python')} | xmllint: {env.get('xmllint') or 'not found'} | "
        f"target {env.get('target_fps')} fps, {env.get('target_format', {}).get('width')}x"
        f"{env.get('target_format', {}).get('height')}, frameDuration={env.get('target_format', {}).get('frameDuration')}"
    )

    syntax = report["xml_syntax"]
    security = report.get("xml_security") or {"ok": True, "violations": []}
    if syntax.get("ok") is None:
        lines.append("[1] XML syntax: NOT PARSED (rejected before parsing by external-reference safety check)")
        for violation in security.get("violations", []):
            lines.append(f"    rejected: {violation}")
        dtd = report.get("dtd") or {}
        lines.append(f"[7] DTD validation: NOT RUN ({dtd.get('reason') or 'rejected before parsing'})")
        lines.append("Errors (hard):")
        for error in report.get("errors", []):
            lines.append(f"  - {error}")
        lines.append(
            f"Summary: hard_errors={report['summary'].get('hard_errors')} "
            f"reference_findings={report['summary'].get('reference_findings')} "
            f"exit={report['summary'].get('exit_code')}"
        )
        return "\n".join(lines)
    if syntax.get("ok"):
        lines.append(f"[1] XML syntax: PASS (root=<{syntax.get('root_tag')}>; external DOCTYPE/ENTITY precheck: PASS)")
    else:
        lines.append(
            f"[1] XML syntax: FAIL (line {syntax.get('line')}, column {syntax.get('column')}): "
            f"{syntax.get('error')}"
        )
        dtd = report.get("dtd") or {}
        lines.append(f"[7] DTD validation: NOT RUN ({dtd.get('reason') or 'XML syntax invalid'})")
        lines.append("Errors:")
        for error in report.get("errors", []):
            lines.append(f"  - {error}")
        lines.append(
            f"Summary: hard_errors={report['summary'].get('hard_errors')} "
            f"reference_findings={report['summary'].get('reference_findings')} "
            f"exit={report['summary'].get('exit_code')}"
        )
        return "\n".join(lines)

    structure = report.get("structure") or {}
    version = structure.get("version", {})
    hierarchy = structure.get("hierarchy", {})
    lines.append(
        f"[2] FCPXML version & hierarchy: {'PASS' if hierarchy.get('ok') and version.get('ok') else 'FAIL'} "
        f"(version={version.get('actual')!r}, expected={version.get('expected')!r}; "
        f"chain={hierarchy.get('chain')}; event={hierarchy.get('event_name')!r}; "
        f"project={hierarchy.get('project_name')!r})"
    )
    fmt = structure.get("format")
    if fmt:
        derived = fmt.get("derived_fps") or {}
        lines.append(
            f"[3] Format: {'PASS' if fmt.get('ok') else 'FAIL'} "
            f"(id={fmt.get('id')}, name={fmt.get('name')!r}, width={fmt.get('width')}, "
            f"height={fmt.get('height')}, frameDuration={fmt.get('frameDuration', {}).get('raw')!r} "
            f"=> {derived.get('num')}/{derived.get('den')} fps; checks={fmt.get('checks')})"
        )
    else:
        lines.append("[3] Format: FAIL (no resolved <format> resource)")
    seq = structure.get("sequence") or {}
    seq_dur = (seq.get("duration") or {}).get("raw") if seq else None
    seq_tc = (seq.get("duration") or {}).get("timecode") if seq else None
    lines.append(
        f"    Sequence: duration={seq_dur!r} ({seq_tc}), tcStart="
        f"{(seq.get('tcStart') or {}).get('raw') if seq.get('tcStart') else None!r}, "
        f"tcFormat={seq.get('tcFormat')!r}"
    )

    res = report.get("resources") or {}
    refs = res.get("idref_summary", {})
    lanes_summary = res.get("lane_summary", {})
    lines.append(f"[4] Resources & IDs: {'PASS' if res.get('ok') else 'FAIL'}")
    lines.append(
        f"    resources={res.get('declared')} {res.get('counts')}; "
        f"refs={refs.get('ref_resolved')}/{refs.get('ref_total')} resolved; "
        f"format refs={refs.get('format_resolved')}/{refs.get('format_total')} resolved; "
        f"lanes={lanes_summary.get('valid')}/{lanes_summary.get('total')} valid integers"
    )
    lines.append(
        f"    unused resources={res.get('unused_resource_ids') or 'none'}; "
        f"unused style defs={res.get('unused_style_def_ids') or 'none'}; "
        f"duplicate resource IDs={[d['id'] for d in res.get('duplicate_resource_ids', [])] or 'none'}; "
        f"duplicate media srcs={[d['ids'] for d in res.get('duplicate_media_srcs', [])] or 'none'}; "
        f"duplicate resource names={[d['ids'] for d in res.get('duplicate_names', [])] or 'none'}"
    )
    lines.append(f"[5] Structure & anchors: {'PASS' if structure.get('ok') else 'FAIL'}")
    main_clips = structure.get("main_clips", [])
    lines.append(f"    main spine asset-clips: {len(main_clips)}")
    for clip in main_clips:
        lines.append(
            f"      {clip['id']}: ref={clip.get('ref')} ({clip.get('resource_tag')} "
            f"{clip.get('resource_name')!r}) offset={clip.get('offset_frames')}f "
            f"({clip.get('offset_timecode')}) start={clip.get('start_frames')}f "
            f"({clip.get('start_timecode')}) duration={clip.get('duration_frames')}f "
            f"({clip.get('duration_timecode')})"
        )
    connected = structure.get("connected", {})
    for group_label, group_key in (
        ("overlay", "overlays"),
        ("title", "titles"),
        ("audio", "audio"),
        ("other", "other"),
    ):
        for item in connected.get(group_key, []):
            text = f" {item.get('text')!r}" if group_key == "titles" else ""
            lines.append(
                f"      {group_label} {item.get('label')}: parent=c{item.get('parent_index')} "
                f"lane={item.get('lane')} offset={item.get('offset_frames')}f "
                f"({item.get('offset_timecode')}) duration={item.get('duration_frames')}f{text}"
            )
    if structure.get("lane_collisions"):
        lines.append(f"    lane collisions: {structure.get('lane_collisions')}")

    media_refs = report.get("media_refs", [])
    media_errors = sum(1 for m in media_refs if not m.get("ok"))
    media_warnings = sum(1 for m in media_refs if m.get("ok") and m.get("has_warnings"))
    media_status = "PASS" if media_errors == 0 and media_warnings == 0 else ("PASS(with warnings)" if media_errors == 0 else "FAIL")
    lines.append(f"[6] Media refs (local file:// existence & URI encoding): {media_status} ({len(media_refs)} checked)")
    for item in media_refs:
        issues = item.get("issues", [])
        issue_text = (
            "; ".join(f"{i['severity']}:{i['code']}" for i in issues) if issues else "none"
        )
        lines.append(
            f"    - {item.get('resource_id')} {item.get('resource_name')!r}: src={item.get('src')} "
            f"exists={item.get('exists')} is_file={item.get('is_file')} issues={issue_text}"
        )

    dtd = report.get("dtd") or {}
    dtd_status = dtd.get("status")
    dtd_label = {
        "passed": "PASS",
        "failed": "FAIL",
        "missing": "MISSING DTD",
        "not_run": "NOT RUN",
        "tool_missing": "XMLLINT MISSING",
    }.get(dtd_status, str(dtd_status).upper())
    lines.append(f"[7] DTD validation (xmllint --nonet --noout --dtdvalid): {dtd_label}")
    if dtd.get("path"):
        lines.append(
            f"    DTD: {dtd.get('path')} (source={dtd.get('source')}, "
            f"bytes={dtd.get('size_bytes')}, sha256={dtd.get('sha256')})"
        )
    if dtd.get("reason"):
        lines.append(f"    reason: {dtd.get('reason')}")
    if dtd.get("probed_paths") and dtd_status == "missing":
        lines.append(f"    probed paths: {', '.join(dtd.get('probed_paths'))}")
    if dtd.get("staged_for_xmllint"):
        lines.append(
            "    note: DTD path contains spaces; xmllint received a temporary symlink/copy outside the repository"
        )
    if dtd.get("command"):
        lines.append(f"    command: {' '.join(dtd.get('command'))}")
    if dtd.get("first_error"):
        lines.append(f"    first error: {dtd.get('first_error')}")
    for output_line in dtd.get("output", []):
        lines.append(f"    xmllint: {output_line}")

    ref = report.get("reference") or {}
    if ref.get("available"):
        checks = ref.get("checks", {})
        lines.append(
            f"[8] Reference comparison vs expected.json ({ref.get('fps')} fps): "
            f"{'PASS' if ref.get('pass') else 'FAIL'} ({len(ref.get('findings', []))} finding(s))"
        )
        main_check = checks.get("main_track", {})
        lines.append(
            f"    main track: {main_check.get('matched')}/{main_check.get('total')} clips match; "
            f"asset IDs consistent={main_check.get('asset_identity_ok')}"
        )
        overlay = checks.get("overlay")
        if overlay:
            lines.append(
                f"    overlay {overlay.get('id')}: {'PASS' if overlay.get('ok') else 'FAIL'}; "
                f"checks={overlay.get('checks')}; deltas={overlay.get('deltas')}; "
                f"unexpected={overlay.get('unexpected_count', 0)}"
            )
        caps = checks.get("captions", {})
        lines.append(
            f"    captions: {caps.get('matched')}/{caps.get('total')} match"
        )
        for cap in caps.get("items", []):
            lines.append(
                f"      {cap.get('id')}: {'PASS' if cap.get('ok') else 'FAIL'}; "
                f"checks={cap.get('checks')}; deltas={cap.get('deltas')}"
            )
        audio = checks.get("audio")
        if audio:
            lines.append(
                f"    audio {audio.get('id')}: {'PASS' if audio.get('ok') else 'FAIL'}; "
                f"checks={audio.get('checks')}; deltas={audio.get('deltas')}; "
                f"unexpected={audio.get('unexpected_count', 0)}"
            )
        markers = checks.get("markers", {})
        lines.append(
            f"    markers: expected={markers.get('expected')} actual={markers.get('actual')} "
            f"ok={markers.get('ok')}"
        )
        if ref.get("findings"):
            lines.append("    Findings sorted by expected timeline timecode:")
            for finding in ref["findings"]:
                lines.append(
                    f"      {finding.get('timecode')} [frame {finding.get('sort_frame')}] "
                    f"[{finding.get('kind')}:{finding.get('id')}] {finding.get('message')}"
                )
    else:
        lines.append(
            f"[8] Reference comparison: SKIPPED "
            f"({ref.get('expected_path') or 'no expected fixture'})"
        )

    observations = report.get("observations", [])
    if observations:
        lines.append("Observations (informational, not hard errors):")
        for item in observations:
            lines.append(f"  - {item}")
    if report.get("warnings"):
        lines.append("Warnings:")
        for warning in report["warnings"]:
            lines.append(f"  - {warning}")
    if report.get("errors"):
        lines.append("Errors (hard):")
        for error in report["errors"]:
            lines.append(f"  - {error}")
    else:
        lines.append("Errors (hard): none")
    summary = report.get("summary", {})
    lines.append(
        f"Summary: file_level_ok={summary.get('file_level_ok')} "
        f"reference_ok={summary.get('reference_ok')} hard_errors={summary.get('hard_errors')} "
        f"warnings={summary.get('warnings')} reference_findings={summary.get('reference_findings')} "
        f"dtd={summary.get('dtd_status')} exit={summary.get('exit_code')}"
    )
    return "\n".join(lines)


# ---------------------------------------------------------------------------
# Self-test


def run_self_test():
    results = []

    def check(name, condition, detail=""):
        results.append((name, bool(condition), detail))

    # Exact rational time parsing and 25 fps timecode.
    def rejects_time(value):
        try:
            parse_time_seconds(value)
            return False
        except ValueError:
            return True

    check("time: 1/25s", parse_time_seconds("1/25s") == Fraction(1, 25))
    check("time: 12000/1000s = 12s", parse_time_seconds("12000/1000s") == Fraction(12, 1))
    check("time: 1875/25s = 75s", parse_time_seconds("1875/25s") == Fraction(75, 1))
    check("time: invalid '12' rejected", rejects_time("12"))
    check("time: zero denominator rejected", rejects_time("1/0s"))
    check("time: missing/non-time suffix '12x' rejected", rejects_time("12x"))
    check("timecode: 0f", format_timecode(Fraction(0), Fraction(25)) == "00:00:00:00")
    check("timecode: 100f", format_timecode(Fraction(100), Fraction(25)) == "00:00:04:00")
    check("timecode: 1875f", format_timecode(Fraction(1875), Fraction(25)) == "00:01:15:00")

    # XML external-reference precheck.
    check(
        "xml safety: normal <!DOCTYPE fcpxml> allowed",
        scan_external_xml_references(b'<?xml version="1.0"?><!DOCTYPE fcpxml><fcpxml/>') == [],
    )
    external_doctype = scan_external_xml_references(
        b'<!DOCTYPE fcpxml SYSTEM "http://127.0.0.1:9/evil.dtd"><fcpxml/>'
    )
    check(
        "xml safety: external DOCTYPE SYSTEM rejected",
        len(external_doctype) == 1 and "DOCTYPE" in external_doctype[0],
        external_doctype,
    )
    external_public = scan_external_xml_references(
        b'<!DOCTYPE fcpxml PUBLIC "-//evil//DTD//EN" "http://127.0.0.1:9/evil.dtd"><fcpxml/>'
    )
    check(
        "xml safety: external DOCTYPE PUBLIC rejected",
        len(external_public) == 1 and "DOCTYPE" in external_public[0],
        external_public,
    )
    external_entity = scan_external_xml_references(
        b'<!DOCTYPE fcpxml [ <!ENTITY xxe SYSTEM "http://127.0.0.1:9/evil"> ]><fcpxml/>'
    )
    check(
        "xml safety: external ENTITY SYSTEM rejected",
        any("ENTITY" in violation for violation in external_entity),
        external_entity,
    )
    quoted_keyword = scan_external_xml_references(
        b'<!DOCTYPE fcpxml [ <!ENTITY ok "SYSTEM"> ]><fcpxml/>'
    )
    check(
        "xml safety: quoted SYSTEM in internal entity not false-positive",
        quoted_keyword == [],
        quoted_keyword,
    )

    with tempfile.TemporaryDirectory(prefix="cutline-fcpxml-selftest-") as tmp:
        root = Path(tmp)
        special_name = "测试 素材%#1.mov"
        media = root / special_name
        media.write_bytes(b"selftest")
        encoded_uri = media.as_uri()  # percent-encodes non-ASCII, space, %, #
        good = inspect_file_uri(encoded_uri)
        check("uri: encoded Chinese/space/percent/hash resolves", good["ok"] and good["exists"] and good["is_file"] and not good["has_warnings"], encoded_uri)
        raw_uri = "file://" + str(media)
        bad = inspect_file_uri(raw_uri)
        bad_codes = {issue["code"] for issue in bad["issues"]}
        bad_severity = {issue["code"]: issue["severity"] for issue in bad["issues"]}
        expected_bad = {
            "unescaped_space",
            "unescaped_non_ascii",
            "malformed_percent_escape",
            "raw_hash_delimiter",
            "local_path_missing",
        }
        check(
            "uri: raw Chinese/space/percent/hash flagged as hard errors",
            (not bad["ok"])
            and expected_bad.issubset(bad_codes)
            and bad_severity.get("unescaped_space") == "error"
            and bad_severity.get("unescaped_non_ascii") == "error",
            f"codes={sorted(bad_codes)}",
        )

        plain_name = "中文 空格.mov"
        plain_media = root / plain_name
        plain_media.write_bytes(b"selftest")
        raw_plain = inspect_file_uri("file://" + str(plain_media))
        plain_codes = {issue["code"] for issue in raw_plain["issues"]}
        check(
            "uri: unencoded non-ASCII/space is hard error even if local file exists",
            (not raw_plain["ok"])
            and raw_plain["exists"] is True
            and {"unescaped_space", "unescaped_non_ascii"}.issubset(plain_codes),
            f"codes={sorted(plain_codes)}",
        )
        parsed_encoded = urlsplit(encoded_uri)
        localhost_uri = "FILE://LOCALHOST" + parsed_encoded.path
        localhost = inspect_file_uri(localhost_uri)
        check(
            "uri: FILE://LOCALHOST/... (case-insensitive host/scheme) resolves locally",
            localhost["ok"] and localhost["exists"] is True and localhost["is_file"] is True,
            localhost_uri,
        )
        missing = inspect_file_uri((root / "missing.mov").as_uri())
        check(
            "uri: missing local file flagged",
            (not missing["ok"]) and any(i["code"] == "local_path_missing" for i in missing["issues"]),
        )
        remote = inspect_file_uri("https://example.invalid/a.mov")
        check(
            "uri: remote http URI rejected without access",
            (not remote["ok"]) and any(i["code"] == "not_file_uri" for i in remote["issues"]),
        )
        remote_host = inspect_file_uri("file://example.invalid/a.mov")
        check(
            "uri: non-local file host rejected without access",
            (not remote_host["ok"]) and any(i["code"] == "nonlocal_file_host" for i in remote_host["issues"]),
        )

        # --report path must never overwrite the input via same path/hard link/symlink.
        target = root / "input.fcpxml"
        target.write_bytes(b"<fcpxml/>")
        same_conflict = report_target_conflict(target, target)
        hardlink = root / "hardlink-report.json"
        os.link(target, hardlink)
        hardlink_conflict = report_target_conflict(target, hardlink)
        symlink_path = root / "symlink-report.json"
        os.symlink(target, symlink_path)
        symlink_conflict = report_target_conflict(target, symlink_path)
        safe_report_path = root / "safe-report.json"
        safe_conflict = report_target_conflict(target, safe_report_path)
        check("report guard: same path rejected", bool(same_conflict))
        check("report guard: hard link to input rejected", bool(hardlink_conflict))
        check("report guard: symlink to input rejected", bool(symlink_conflict))
        check("report guard: unrelated report path allowed", safe_conflict is None)
        before_sha = sha256_file(target)
        write_report_atomically(safe_report_path, "{\"ok\": true}\n", target, before_sha)
        check(
            "report writer: writes safe report and preserves input hash",
            safe_report_path.is_file() and sha256_file(target) == before_sha,
        )

    failed = [r for r in results if not r[1]]
    for name, ok, detail in results:
        suffix = f" ({detail})" if detail else ""
        print(f"SELF-TEST {'PASS' if ok else 'FAIL'}: {name}{suffix}")
    print(f"SELF-TEST SUMMARY: passed={len(results) - len(failed)} failed={len(failed)}")
    return 0 if not failed else 1


# ---------------------------------------------------------------------------
# CLI


def build_parser():
    parser = argparse.ArgumentParser(
        description=(
            "Read-only independent verification for Cutline FCPXML 1.10 handoff files: "
            "XML syntax, resources/refs/lanes, structure/anchors, local media URIs, "
            "T01 reference timing, and Apple DTD validation via xmllint."
        )
    )
    parser.add_argument(
        "fcpxml",
        nargs="?",
        help="FCPXML file to verify (never modified)",
    )
    parser.add_argument(
        "--dtd",
        help="Path to FCPXMLv1_10.dtd (default: $FCPXML_DTD or common Final Cut Pro app paths)",
    )
    parser.add_argument(
        "--expected",
        help="Reference expectation JSON (default: tests/fixtures/handoff/v1/expected.json in this repository)",
    )
    parser.add_argument(
        "--no-expected",
        action="store_true",
        help="Skip the T01 reference timing comparison",
    )
    parser.add_argument(
        "--report",
        help="Write the structured JSON report via atomic replace; refuses an input alias (same path/hardlink/symlink/case alias)",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Print the structured JSON report to stdout instead of human-readable text",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run internal time/URI self-tests in an isolated temporary directory and exit",
    )
    return parser


def main(argv=None):
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.self_test:
        return run_self_test()
    if not args.fcpxml:
        parser.error("fcpxml path is required unless --self-test is used")
    input_path = Path(args.fcpxml).expanduser()
    if not input_path.is_file():
        print(f"ERROR: input FCPXML not found or not a file: {input_path}", file=sys.stderr)
        return 2
    input_abs = input_path.resolve()

    report_path = Path(args.report).expanduser() if args.report else None
    if report_path is not None:
        conflict = report_target_conflict(input_abs, report_path)
        if conflict:
            print(
                f"ERROR: --report path conflicts with input FCPXML: {report_path} {conflict}",
                file=sys.stderr,
            )
            return 2

    try:
        report = verify_document(input_abs, args.dtd, args.expected, args.no_expected)
    except ConfigError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2

    if report_path is not None:
        report_text = json.dumps(to_jsonable(report), ensure_ascii=False, indent=2) + "\n"
        try:
            write_report_atomically(
                report_path, report_text, input_abs, report.get("input", {}).get("sha256")
            )
        except ConfigError as exc:
            print(f"ERROR: {exc}", file=sys.stderr)
            return 2

    if args.json:
        print(json.dumps(to_jsonable(report), ensure_ascii=False, indent=2))
    else:
        print(render_text(report))
    return int(report["summary"]["exit_code"])


if __name__ == "__main__":
    sys.exit(main())
