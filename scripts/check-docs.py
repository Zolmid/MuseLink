#!/usr/bin/env python3
"""Check the public Markdown tree and paired MuseLink examples from the repo root."""

import json
import os
import re
import subprocess
import sys
from collections import defaultdict
from pathlib import Path
from urllib.parse import unquote, urlsplit

LINK = re.compile(r"\[([^]]*)\](?:\(\s*|:\s+)(?:<([^>]+)>|([^\s)]+))")


def chinese(page):
    return page.with_suffix(".zh-CN.md")


def scan(page, targets, errors):
    """Collect local links and fenced examples separately, preserving exact bytes."""
    links = set()
    blocks = defaultdict(list)
    lines = enumerate(page.read_bytes().decode().splitlines(keepends=True), 1)
    for number, line in lines:
        fence = re.match(r"^ {0,3}(`{3,}|~{3,})[ \t]*(\S*)", line)
        if fence:
            marker, language = fence.groups()
            body = []
            for _, content in lines:
                end = content.strip()
                if end.startswith(marker) and not end.strip(marker[0]):
                    break
                body.append(content)
            else:
                errors.append(f"{page}:{number}: unclosed code fence")
            blocks[language.lower()].append((number, "".join(body)))
            continue

        # Inline links, images and reference definitions. Ignore example markup in code spans.
        line = re.sub(r"`[^`]*`", "", line)
        for label, quoted, plain in LINK.findall(line):
            url = urlsplit(quoted or plain)
            if url.scheme or url.netloc or not url.path:
                continue
            dest = Path(os.path.normpath(page.parent / unquote(url.path)))
            if dest not in targets:
                errors.append(f"{page}:{number}: missing public link target {dest}")
            links.add((label, dest))
    return links, blocks


def shape(value):
    """Keep operation names, keys, array shape and types while allowing translated text."""
    if isinstance(value, dict):
        return {k: v if k in ("op", "method", "join_mode", "channel", "group_number") else shape(v) for k, v in value.items()}
    if isinstance(value, list):
        return [shape(v) for v in value]
    return str if isinstance(value, str) else (type(value), value)


def examples(page, blocks, errors):
    commands = []
    for start, body in blocks["json"]:
        for number, line in enumerate(body.splitlines(), start + 1):
            if not line.strip():
                continue
            try:
                command = json.loads(line)
                if not isinstance(command, dict):
                    raise ValueError("expected a JSON object")
                commands.append(shape(command))
            except ValueError as exc:
                errors.append(f"{page}:{number}: {exc}")
    if not commands:
        errors.append(f"{page}: missing JSON examples")
    return commands


def main():
    paths = subprocess.check_output(
        ["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z"]
    ).decode().split("\0")
    files = {Path(p) for p in paths if p and Path(p).is_file()}
    targets = files | {parent for path in files for parent in path.parents}
    errors = []
    links, blocks = {}, {}
    for page in sorted(files):
        if page.suffix == ".md":
            links[page], blocks[page] = scan(page, targets, errors)

    readme = Path("README.md")
    api = Path("docs/api.md")
    bootstrap = Path("docs/bootstrap.md")
    pages = {readme, api, bootstrap}
    for page in links:
        if page.parts[0] == "docs":
            pages.add(page.with_name(page.stem.removesuffix(".zh-CN") + ".md"))
    skill = Path("skills/muselink/SKILL.md")
    for guide in (skill, chinese(skill)):
        if guide not in links:
            errors.append(f"missing {guide}")

    for page in sorted(pages):
        pair = {"English": page, "简体中文": chinese(page)}
        for source in pair.values():
            if source not in links:
                errors.append(f"missing {source}")
                continue
            for label, target in pair.items():
                if (label, target) not in links[source]:
                    errors.append(f"{source}: expected [{label}]({target.name})")

    # A language switch must not conceal a page missing from its own navigation.
    for root, edition in [(readme, pages), (chinese(readme), {chinese(p) for p in pages})]:
        if root not in links:
            continue
        seen = set()
        todo = [root]
        while todo:
            page = todo.pop()
            if page in seen:
                continue
            seen.add(page)
            todo.extend(dest for _, dest in links.get(page, ()) if dest in edition)
        for page in sorted(edition - seen):
            errors.append(f"{page}: unreachable from {root}")

    install = Path("docs/client-install.md")
    guides = (skill, chinese(skill), install, chinese(install), bootstrap, chinese(bootstrap))
    for page in (readme, chinese(readme), *guides):
        path = ("设置 → 权限 → 直接网络协议 → 其他 TCP 连接" if page.stem.endswith(".zh-CN")
                else "Settings → Permissions → Direct Network Protocols → Other TCP Connections")
        intro = page.read_text().split("\n> " if page in (readme, chinese(readme)) else "```bash", 1)[0]
        if path not in intro:
            errors.append(f"{page}: show the Muse network setting before the first install command")
    examples_by_page = [blocks.get(p, {}).get("bash", []) for p in guides]
    if (not all(examples_by_page)
            or len({b[0][1] for b in examples_by_page}) != 1
            or "https://muselink.zolmid.com/install.sh" not in examples_by_page[0][0][1]):
        errors.append("expected matching install commands in all installation guides")
    key = Path("release-key.hex").read_text().strip()
    if not re.fullmatch(r"[0-9a-f]{64}", key) or f"pub={key}" not in Path("scripts/install.sh").read_text().splitlines():
        errors.append("installer key must match release-key.hex")
    count = 0
    for page in sorted(pages | {skill}):
        pair = (page, chinese(page))
        if not all(p in blocks for p in pair):
            continue
        if page not in {api, skill, Path("docs/admission.md")} and not any(blocks[p]["json"] for p in pair):
            continue
        commands, translated = (examples(p, blocks[p], errors) for p in pair)
        if commands != translated:
            errors.append(f"{page}: JSON examples differ in order or structure")
        count += len(commands)

    if errors:
        sys.exit("\n".join(errors))
    print(f"Checked {len(links)} Markdown files, {len(pages)} bilingual pairs "
          f"plus two Agent guides and {count} paired JSON examples.")


if __name__ == "__main__":
    main()
