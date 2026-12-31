#!/usr/bin/env python3
"""Automated static-site, SEO, JSON-LD, sitemap, link, and invite-hash validator.

Pure Python 3 standard library. Exits 0 on pass, 1 on any failure.
"""

from __future__ import annotations

import argparse
from html.parser import HTMLParser
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
from urllib.parse import urlparse
import xml.etree.ElementTree as ET

SITE_ORIGIN = "https://ryme.chat"
MIN_DESC_LEN = 120
MAX_DESC_LEN = 160
SKIP_SCHEMES = ("http://", "https://", "ryme://", "mailto:", "data:", "javascript:", "tel:")


class PageParser(HTMLParser):
    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.in_title = False
        self.title_parts: list[str] = []
        self.description: str | None = None
        self.canonical: str | None = None
        self.h1_count = 0
        self.in_script = False
        self.script_type = ""
        self.script_parts: list[str] = []
        self.ld_json_blocks: list[str] = []
        self.scripts: list[str] = []
        self.links: list[tuple[str, str]] = []  # (attr, value)

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        tag = tag.lower()
        attr_map = {k.lower(): (v or "") for k, v in attrs}

        if tag == "title":
            self.in_title = True
        elif tag == "h1":
            self.h1_count += 1
        elif tag == "meta":
            if attr_map.get("name", "").lower() == "description":
                self.description = attr_map.get("content", "")
        elif tag == "link":
            rel = attr_map.get("rel", "").lower().split()
            if "canonical" in rel:
                self.canonical = attr_map.get("href", "")
        elif tag == "script":
            self.in_script = True
            self.script_type = attr_map.get("type", "").lower().strip()
            self.script_parts = []

        if "href" in attr_map and attr_map["href"]:
            self.links.append(("href", attr_map["href"]))
        if "src" in attr_map and attr_map["src"]:
            self.links.append(("src", attr_map["src"]))
        if "srcset" in attr_map and attr_map["srcset"]:
            for candidate in attr_map["srcset"].split(","):
                url = candidate.strip().split()[0] if candidate.strip() else ""
                if url:
                    self.links.append(("srcset", url))

    def handle_endtag(self, tag: str) -> None:
        tag = tag.lower()
        if tag == "title":
            self.in_title = False
        elif tag == "script" and self.in_script:
            raw = "".join(self.script_parts)
            if self.script_type == "application/ld+json":
                self.ld_json_blocks.append(raw)
            else:
                self.scripts.append(raw)
            self.in_script = False
            self.script_type = ""
            self.script_parts = []

    def handle_data(self, data: str) -> None:
        if self.in_title:
            self.title_parts.append(data)
        if self.in_script:
            self.script_parts.append(data)

    @property
    def title(self) -> str:
        return " ".join("".join(self.title_parts).split())


def resolve_local_target(site_dir: Path, source_file: Path, raw_ref: str) -> Path | None:
    """Resolve a local href/src or sitemap path to an actual file inside `site_dir`."""
    ref = raw_ref.strip()
    if not ref or ref.startswith("#") or ref.lower().startswith(SKIP_SCHEMES):
        return None
    # Strip query string and fragment
    clean = ref.split("#", 1)[0].split("?", 1)[0]
    if not clean:
        return None
    if clean.startswith("/"):
        candidate = (site_dir / clean.lstrip("/")).resolve()
    else:
        candidate = (source_file.parent / clean).resolve()

    try:
        candidate.relative_to(site_dir.resolve())
    except ValueError:
        return Path("__OUTSIDE_SITE__")

    if candidate.is_file():
        return candidate
    if clean.endswith("/"):
        idx = candidate / "index.html"
        return idx if idx.is_file() else None
    html_file = candidate.with_suffix(".html") if not candidate.suffix else None
    if html_file and html_file.is_file():
        return html_file
    if candidate.is_dir():
        idx = candidate / "index.html"
        if idx.is_file():
            return idx
    return None


def resolve_sitemap_loc(site_dir: Path, loc: str) -> Path | None:
    parsed = urlparse(loc)
    if f"{parsed.scheme}://{parsed.netloc}" != SITE_ORIGIN:
        return None
    path = parsed.path or "/"
    dummy = site_dir / "index.html"
    return resolve_local_target(site_dir, dummy, path)


def py_place_of(raw: str) -> str | None:
    """Python mirror of site/index.html `placeOf(raw)` for environments without Node."""
    host = raw
    rest = ""
    bracketed = False
    if host.startswith("["):
        bracketed = True
        end = host.find("]")
        if end < 2:
            return None
        rest = host[end + 1 :]
        host = host[1:end]
        if rest != "" and not rest.startswith(":"):
            return None
    else:
        colon = host.rfind(":")
        if colon > 0 and host.find(":") == colon and re.fullmatch(r"\d+", host[colon + 1 :]):
            rest = host[colon:]
            host = host[:colon]
    if not host:
        return None
    if bracketed:
        if ":" not in host or re.fullmatch(r"[0-9A-Fa-f:.]+", host) is None:
            return None
    elif re.search(r"[\s/\[\]:]", host):
        return None
    if rest == "":
        return host
    port_text = rest[1:]
    if not re.fullmatch(r"\d+", port_text):
        return None
    port = int(port_text)
    if port < 1 or port > 65535:
        return None
    return host


def extract_js_function(script: str, name: str) -> str | None:
    """Extract a complete JS function definition using brace-depth matching."""
    match = re.search(rf"function\s+{re.escape(name)}\s*\([^)]*\)\s*\{{", script)
    if not match:
        return None
    start = match.start()
    idx = match.end() - 1
    depth = 0
    in_str: str | None = None
    escaped = False
    while idx < len(script):
        ch = script[idx]
        if in_str is not None:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == in_str:
                in_str = None
        else:
            if ch in ('"', "'"):
                in_str = ch
            elif ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
                if depth == 0:
                    return script[start : idx + 1]
        idx += 1
    return None


def validate_invite_hash_js(
    index_html: Path, errors: list[str], *, require_node: bool = False
) -> None:
    parser = PageParser()
    parser.feed(index_html.read_text(encoding="utf-8"))
    target_script = next((s for s in parser.scripts if "function placeOf" in s), None)
    if target_script is None:
        errors.append("site/index.html: missing invite-hash validator script (`function placeOf`)")
        return

    place_of_js = extract_js_function(target_script, "placeOf")
    if not place_of_js:
        errors.append("site/index.html: could not extract `function placeOf(raw)` body")
        return

    valid_tok = "A" * 86
    cases: list[tuple[str, bool]] = [
        (f"127.0.0.1/{valid_tok}", True),
        (f"127.0.0.1:1542/{valid_tok}", True),
        (f"127.0.0.1:1/{valid_tok}", True),
        (f"203.0.113.4:443/{valid_tok}", True),
        (f"[::1]:1542/{valid_tok}", True),
        (f"[2001:db8::1]/{valid_tok}", True),
        (f"[2001:DB8::1]:443/{valid_tok}", True),
        (f"[::ffff:192.0.2.1]:1542/{valid_tok}", True),
        (f"voice.example/{valid_tok}", True),
        (f"voice.example:65535/{valid_tok}", True),
        (f"127.0.0.1/{'A' * 85}_", True),
        (f"127.0.0.1/{'A' * 85}-", True),
        (f"127.0.0.1:0/{valid_tok}", False),
        (f"127.0.0.1:65536/{valid_tok}", False),
        (f"127.0.0.1:99999/{valid_tok}", False),
        (f"127.0.0.1/{'A' * 85}", False),
        (f"127.0.0.1/{'A' * 87}", False),
        (f"127.0.0.1/{'A' * 85}+", False),
        (f"127.0.0.1/{'A' * 85}=", False),
        (f"127.0.0.1/extra/{valid_tok}", False),
        (f"127.0.0.1/{valid_tok}#frag", False),
        (f"voice.example/{valid_tok}/", False),
        (f"/{valid_tok}", False),
        (f" 127.0.0.1/{valid_tok}", False),
        (f"127.0.0.1 /{valid_tok}", False),
        (f"bad host/{valid_tok}", False),
        (f":1542/{valid_tok}", False),
        (f"[::1/{valid_tok}", False),
        (f"[::1]bad/{valid_tok}", False),
        (f"[::1]:/{valid_tok}", False),
        (f"[not-ipv6]/{valid_tok}", False),
        (f"[::1;bad]/{valid_tok}", False),
        (f"127.0.0.1:abc/{valid_tok}", False),
        ("no-slash", False),
    ]

    node = shutil.which("node")
    if node:
        driver = (
            f"{place_of_js}\n"
            "const cases = JSON.parse(process.argv[1]);\n"
            "for (const [body, expected] of cases) {\n"
            "  const slash = body.indexOf('/');\n"
            "  let ok = false;\n"
            "  if (slash >= 1) {\n"
            "    const place = body.slice(0, slash);\n"
            "    const token = body.slice(slash + 1);\n"
            "    ok = token.length === 86 && /^[A-Za-z0-9_-]+$/.test(token) && Boolean(placeOf(place));\n"
            "  }\n"
            "  if (ok !== expected) {\n"
            "    console.error('FAIL', body, 'got', ok, 'expected', expected);\n"
            "    process.exit(1);\n"
            "  }\n"
            "}\n"
            "console.log('OK', cases.length);\n"
        )
        proc = subprocess.run(
            [node, "-e", driver, json.dumps(cases)],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode != 0:
            errors.append(f"invite-hash JS (node): {proc.stderr.strip() or proc.stdout.strip()}")
        else:
            print(f"[PASS] invite-hash JS validator executed via node ({node}, {len(cases)} vectors)")
        return

    if require_node:
        print("[FAIL] node not found on PATH (--require-node was specified)")
        errors.append("invite-hash JS: --require-node was passed, but 'node' was not found on PATH")
        return

    # Fallback when node is not installed: static contract checks + Python mirror.
    print("[FALLBACK] node not found on PATH; verifying extracted JS guards + Python mirror")
    required_guards = [
        "token.length !== 86",
        "/^[A-Za-z0-9_-]+$/",
        "port < 1 || port > 65535",
        r"/[\s\/\[\]:]/",
        r"/^[0-9A-Fa-f:.]+$/",
        'rest.charAt(0) !== ":"',
        r"/^\d+$/",
    ]
    for guard in required_guards:
        if guard not in target_script:
            errors.append(f"site/index.html: invite-hash JS missing expected guard: {guard}")

    for body, expected in cases:
        slash = body.find("/")
        if slash < 1:
            ok = False
        else:
            place = body[:slash]
            token = body[slash + 1 :]
            ok = (
                len(token) == 86
                and re.fullmatch(r"[A-Za-z0-9_-]+", token) is not None
                and py_place_of(place) is not None
            )
        if ok != expected:
            errors.append(f"invite-hash mirror failed for {body!r}: got {ok}, expected {expected}")
    if not any("invite-hash" in e for e in errors):
        print(
            f"[PASS] invite-hash JS static guards & Python mirror "
            f"({len(cases)} vectors, fallback: node not executed)"
        )


def main(argv: list[str] | None = None) -> int:
    arg_parser = argparse.ArgumentParser(
        description="Automated static-site, SEO, JSON-LD, sitemap, link, and invite-hash validator."
    )
    arg_parser.add_argument(
        "--require-node",
        action="store_true",
        help="Fail with exit code 1 if 'node' is not found on PATH instead of falling back to the Python mirror.",
    )
    args = arg_parser.parse_args(argv)

    repo_root = Path(__file__).resolve().parent.parent
    site_dir = repo_root / "site"
    if not site_dir.is_dir():
        print(f"[FAIL] site directory not found: {site_dir}")
        return 1

    html_files = sorted(site_dir.rglob("*.html"))
    if not html_files:
        print(f"[FAIL] no HTML files found under {site_dir}")
        return 1

    errors: list[str] = []
    titles_seen: dict[str, Path] = {}

    print(f"Auditing {len(html_files)} HTML pages under {site_dir.relative_to(repo_root)}/...\n")
    for html_path in html_files:
        rel = html_path.relative_to(site_dir)
        parser = PageParser()
        parser.feed(html_path.read_text(encoding="utf-8"))
        page_errors: list[str] = []

        # Title: non-empty and unique
        title = parser.title
        if not title:
            page_errors.append("missing or empty <title>")
        elif title in titles_seen:
            page_errors.append(f"duplicate <title> {title!r} (also in {titles_seen[title]})")
        else:
            titles_seen[title] = rel

        # Description: present and 120-160 chars
        desc = parser.description
        desc_info = "MISSING"
        if desc is None:
            page_errors.append("missing <meta name=\"description\">")
        else:
            desc_len = len(desc)
            desc_info = f"{desc_len} chars"
            if not (MIN_DESC_LEN <= desc_len <= MAX_DESC_LEN):
                page_errors.append(
                    f"meta description length {desc_len} outside [{MIN_DESC_LEN}, {MAX_DESC_LEN}]"
                )

        # Exactly one <h1>
        if parser.h1_count != 1:
            page_errors.append(f"expected exactly 1 <h1>, found {parser.h1_count}")

        # Canonical link
        canonical = parser.canonical
        if not canonical:
            page_errors.append("missing <link rel=\"canonical\">")
        elif not canonical.startswith(f"{SITE_ORIGIN}/"):
            page_errors.append(f"canonical must start with {SITE_ORIGIN}/, got {canonical!r}")

        # JSON-LD blocks
        for idx, raw_json in enumerate(parser.ld_json_blocks):
            try:
                data = json.loads(raw_json)
            except json.JSONDecodeError as exc:
                page_errors.append(f"ld+json block #{idx + 1} invalid JSON: {exc}")
                continue
            items = data if isinstance(data, list) else [data]
            for item in items:
                if not isinstance(item, dict):
                    page_errors.append(f"ld+json block #{idx + 1} entry is not a JSON object")
                else:
                    if "@context" not in item:
                        page_errors.append(f"ld+json block #{idx + 1} missing @context")
                    if "@type" not in item:
                        page_errors.append(f"ld+json block #{idx + 1} missing @type")

        # Local href / src resolution
        broken_links = 0
        for attr, ref in parser.links:
            if ref.strip().startswith("#") or ref.strip().lower().startswith(SKIP_SCHEMES):
                continue
            target = resolve_local_target(site_dir, html_path, ref)
            if target is None or target == Path("__OUTSIDE_SITE__"):
                page_errors.append(f"broken local {attr}={ref!r}")
                broken_links += 1

        status = "PASS" if not page_errors else "FAIL"
        print(
            f"[{status}] {rel} | title={title!r} | desc={desc_info} | "
            f"h1={parser.h1_count} | ld+json={len(parser.ld_json_blocks)} | broken={broken_links}"
        )
        for err in page_errors:
            print(f"       - {err}")
            errors.append(f"{rel}: {err}")

    # Validate sitemap.xml
    print()
    sitemap_path = site_dir / "sitemap.xml"
    sitemap_targets: set[Path] = set()
    if not sitemap_path.is_file():
        errors.append("sitemap.xml: file missing")
        print("[FAIL] sitemap.xml missing")
    else:
        try:
            root = ET.parse(sitemap_path).getroot()
        except ET.ParseError as exc:
            errors.append(f"sitemap.xml: invalid XML: {exc}")
            print(f"[FAIL] sitemap.xml invalid XML: {exc}")
        else:
            locs = [
                (elem.text or "").strip()
                for elem in root.iter()
                if elem.tag.rsplit("}", 1)[-1] == "loc"
            ]
            if not locs:
                errors.append("sitemap.xml: contains no <loc> entries")
            for loc in locs:
                target = resolve_sitemap_loc(site_dir, loc)
                if target is None:
                    errors.append(f"sitemap.xml: <loc> does not resolve on disk: {loc}")
                else:
                    sitemap_targets.add(target.resolve())

            for html_path in html_files:
                if html_path.name == "404.html":
                    continue
                if html_path.resolve() not in sitemap_targets:
                    errors.append(
                        f"sitemap.xml: missing page {html_path.relative_to(site_dir)}"
                    )
            if not any(e.startswith("sitemap.xml:") for e in errors):
                print(f"[PASS] sitemap.xml ({len(locs)} <loc> entries resolved cleanly)")
            else:
                print("[FAIL] sitemap.xml has errors (listed below)")

    # Validate _redirects has no Cloudflare Pages .html 200 rewrite loops
    redirects_path = site_dir / "_redirects"
    if redirects_path.is_file():
        redirect_errors = 0
        for lineno, raw_line in enumerate(
            redirects_path.read_text(encoding="utf-8").splitlines(), start=1
        ):
            line = raw_line.strip()
            if not line or line.startswith("#"):
                continue
            parts = line.split()
            if len(parts) >= 3:
                src, dst, status = parts[0], parts[1], parts[2]
                dst_path = dst.split("?", 1)[0].split("#", 1)[0]
                if (
                    status == "200"
                    and not src.endswith(".html")
                    and dst_path.endswith(".html")
                ):
                    msg = (
                        f"_redirects:{lineno}: rewrite {src!r} -> {dst!r} 200 "
                        "causes ERR_TOO_MANY_REDIRECTS on Cloudflare Pages"
                    )
                    errors.append(msg)
                    print(f"[FAIL] {msg}")
                    redirect_errors += 1
        if redirect_errors == 0:
            print("[PASS] _redirects (no extensionless -> *.html 200 rewrite loops)")

    # Validate demo media assets exist and are referenced from index.html
    index_html = site_dir / "index.html"
    for asset in ("app-demo.webp", "app.png"):
        asset_path = site_dir / asset
        if not asset_path.is_file() or asset_path.stat().st_size == 0:
            errors.append(f"site/{asset}: missing or empty media asset")
            print(f"[FAIL] site/{asset} missing or empty")
    if index_html.is_file():
        idx_text = index_html.read_text(encoding="utf-8")
        missing_refs = [a for a in ("/app-demo.webp", "/app.png") if a not in idx_text]
        if missing_refs:
            msg = f"site/index.html: missing reference(s) to {', '.join(missing_refs)}"
            errors.append(msg)
            print(f"[FAIL] {msg}")
        elif not any(e.startswith("site/app") for e in errors):
            print("[PASS] demo media (app-demo.webp and app.png present and referenced)")

    # Validate invite-hash JS on index.html
    if index_html.is_file():
        validate_invite_hash_js(index_html, errors, require_node=args.require_node)
    else:
        errors.append("site/index.html: file missing")

    print()
    if errors:
        print(f"FAILED with {len(errors)} error(s):")
        for err in errors:
            print(f"  * {err}")
        return 1
    print("ALL SITE CHECKS PASSED.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
