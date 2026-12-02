#!/usr/bin/env python3
import re
import sys

SECTIONS = ("Now", "Next", "Suggested")
AREAS = {"API", "MCP", "CLI", "Monitoring", "Dashboard", "Docs"}
FROM_RE = re.compile(r"^(users|team|@[A-Za-z0-9](?:[A-Za-z0-9-]{0,38}))$")
FIELD_RE = re.compile(r"^- (\w+): (.+)$")


def parse(text):
    items, errors, section, item, fenced = [], [], None, None, False
    for n, line in enumerate(text.splitlines(), 1):
        if line.startswith("```"):
            fenced = not fenced
            continue
        if fenced:
            continue
        if line.startswith("## "):
            name = line[3:].strip()
            section = name if name in SECTIONS else None
            item = None
            continue
        if section is None:
            continue
        if line.startswith("### "):
            item = {"section": section, "title": line[4:].strip(), "line": n, "fields": {}, "text": []}
            items.append(item)
            continue
        if item is None:
            if line.strip():
                errors.append(f"line {n}: text outside an item in ## {section}")
            continue
        field = FIELD_RE.match(line)
        if field and not item["text"]:
            item["fields"][field.group(1)] = field.group(2).strip()
        elif line.strip():
            item["text"].append(line.strip())
    seen = [line[3:].strip() for line in text.splitlines() if line.startswith("## ")]
    for name in SECTIONS:
        if name not in seen:
            errors.append(f"missing section ## {name}")
    titles = set()
    for it in items:
        where = f"line {it['line']} ({it['title']!r})"
        if not 0 < len(it["title"]) <= 80:
            errors.append(f"{where}: title must be 1-80 characters")
        if it["title"].lower() in titles:
            errors.append(f"{where}: duplicate title")
        titles.add(it["title"].lower())
        if set(it["fields"]) != {"area", "from"}:
            errors.append(f"{where}: needs exactly '- area:' and '- from:' lines")
        if it["fields"].get("area") not in AREAS:
            errors.append(f"{where}: area must be one of {', '.join(sorted(AREAS))}")
        if not FROM_RE.match(it["fields"].get("from", "")):
            errors.append(f"{where}: from must be users, team or @github-handle")
        body = " ".join(it["text"])
        if not 0 < len(body) <= 300:
            errors.append(f"{where}: description must be 1-300 characters")
    return items, errors


def self_test():
    good = "## Now\n### A\n- area: API\n- from: users\nDoes a.\n## Next\n## Suggested\n### B\n- area: MCP\n- from: @someone\nDoes b.\n"
    items, errors = parse(good)
    assert errors == [] and [i["title"] for i in items] == ["A", "B"], errors
    bad = "## Now\n### A\n- area: Nope\n- from: me\n## Next\n"
    _, errors = parse(bad)
    assert len(errors) == 4, errors


if __name__ == "__main__":
    self_test()
    path = sys.argv[1] if len(sys.argv) > 1 else "ROADMAP.md"
    items, errors = parse(open(path, encoding="utf-8").read())
    for e in errors:
        print(f"{path}: {e}")
    if errors:
        sys.exit(1)
    print(f"{path}: {len(items)} items OK")
