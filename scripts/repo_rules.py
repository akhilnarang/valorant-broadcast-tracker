"""Repository rules that no compiler or linter checks. `scripts/check.sh` runs them.

python3 scripts/repo_rules.py         # the files git tracks or would add
python3 scripts/repo_rules.py BASE    # the commits after BASE
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

# Docs, comments and examples may only name these. A new one is a deliberate edit here.
HOSTS = {
    "esports-api.service.valorantesports.com",
    "example.invalid",
    "ffmpeg.org",
    "files.akhilnarang.dev",
    "github.com",
    "gql.twitch.tv",
    "player.twitch.tv",
    "twitch.tv",
    "usher.ttvnw.net",
    "valorantesports.com",
    "www.modelscope.cn",
    "www.twitch.tv",
    "www.youtube.com",
    "youtube.com",
}
REPOSITORIES = {
    "PaddlePaddle/PaddleOCR",
    "RapidAI/RapidOCR",
    "akhilnarang/val-esports-backend",
    "akhilnarang/valorant-broadcast-tracker",
    "disintegration/imaging",
}
REPOSITORY = re.compile(r"github\.com[/:]([\w-]+/[\w-]+)")
PRIVATE = re.compile(
    r"/(?:home|Users)/\w+|/root/"
    r"|\b(?:10\.\d{1,3}|192\.168|172\.(?:1[6-9]|2\d|3[01]))(?:\.\d{1,3}){2}\b"
)
URL_HOST = re.compile(r"\w+://([\w.-]+\.[a-z]{2,})")
# Without a scheme a host needs a common ending, or every `file.rs` would be one.
BARE_HOST = re.compile(
    r"(?<![\w@/.-])((?:[\w-]+\.)+"
    r"(?:app|cloud|cn|com|dev|gg|home\.arpa|internal|invalid|io|lan|local|net|org|tv))\b"
)
# A comment in Rust, or in the languages that use `#`. `://` is a URL and `#[` an attribute.
COMMENT = re.compile(r"(?<!:)//.*|(?:^|\s)#\s.*")
HISTORY = re.compile(r"\b(?:ported from|port of|used to be)\b", re.IGNORECASE)
REPO_PATH = re.compile(
    r"(?<![\w./-])(?:assets|deploy|docs|scoreboard|scripts|testdata|vbt|vision)/[\w./-]+"
    r"\.(?:bin|json|md|py|rs|service|sh|toml)\b"
)
LINK = re.compile(r"\]\(([^)#:]+)(?:#[^)]*)?\)")
SILENCED = re.compile(r"#!?\[\s*(?:cfg_attr\([^\]]*)?\b(?:allow|expect)\s*\(")
# What takes the lints away from every crate at once, in a cargo config, a workflow or a script.
OVERRIDES = re.compile(
    r"rustflags|clippy_args|cap-lints|^\s*(?:alias\.)?(?:clippy|fmt)\s*=", re.IGNORECASE
)
# An action whose ref is not a full commit id. One of this repository has none.
UNPINNED = re.compile(r"\buses:\s*(?!['\"]?\./)(?!\S+@[0-9a-f]{40}\b)(\S+)")
# clippy's print lints do not look inside a local macro and do not know `stdout()`.
PRINTS = re.compile(r"\be?print(?:ln)?!")
STREAMS = re.compile(r"(?<!\.)\bstd(?:err|out)\(\)")
# The programs whose own output is on stdout and stderr.
CLIS = {"scoreboard/src/main.rs", "vbt/src/bin/vbt-probe.rs"}
TRACKER_IO = re.compile(
    r"\bstd::(?:\{[^;]*)?\b(?:fs|net|process)\b|\b(?:reqwest|tokio)\b"
)
NOT_PIXELS = re.compile(
    r"^(?:\[dependencies\.)?(?:hyper|ort|reqwest|rten|tokio|ureq)\b", re.MULTILINE
)
# The kinds of cargo target, and their folders in a crate, that may panic and print.
HELPERS = {"bench", "custom-build", "example", "test"}
HELPER_CODE = re.compile(r"(?:benches|examples|tests)/|build\.rs$")
ROOT_ATTRIBUTES = """\
#![forbid(unsafe_code)]
#![warn(
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::unwrap_used
)]
"""
DIGEST = re.compile(r"\b[0-9a-f]{64}\b")
ASSETS = "assets/recognizer/README.md"
STRIPS = "assets/recognizer/strip_templates.json"
PAUSES = "assets/recognizer/pause_templates.json"
STREAM = "vbt/src/stream.rs"
LEXICON = "scoreboard/src/strip.rs"
FFMPEG = "deploy/build-ffmpeg.sh"
VISION = "vision/Cargo.toml"
TOOLCHAIN = "rust-toolchain.toml"
# Asset rows from before this table, whose broadcast or source nobody wrote down.
UNRECORDED = {
    "02650-03135 90",
    "14785-19144 102",
    "Abyss, Ascent, Lotus",
    "HALFTIME card",
    "TECH PAUSE header",
}
# The files that pin a download by URL and sha256.
PINS = [
    FFMPEG,
    "scoreboard/build.rs",
    "scoreboard/tools/prune_head.py",
    "scripts/fetch-testdata.sh",
    "vision/tools/train_digits.py",
]
READS = [*PINS, ASSETS, STRIPS, PAUSES, STREAM, LEXICON, VISION, TOOLCHAIN]

SUBJECT = re.compile(
    r"(?:Revert \")?"
    r"(?:build|chore|ci|deploy|docs|feat|fix|perf|refactor|revert|style|test)(?:\([\w-]+\))?!?: \S"
)
MERGE_SUBJECT = re.compile(r"Merge (?:branch(?:es)?|pull request) ")
# Whole lines, as tools add them. A sentence that mentions one of the names is fine.
AI = r"(?:anthropic|chatgpt|claude|codex|copilot|cursor|devin-ai|gemini|openai)"
ATTRIBUTION = re.compile(
    rf"[\W_]*(?:(?:co-authored|assisted)-by:.*\b{AI}"
    rf"|generated (?:with|by|using) \W*(?:github )?{AI}"
    r"|claude-session:|https?://claude\.(?:ai|com)/\S*\s*$)",
    re.IGNORECASE,
)


def output(*command: str) -> str:
    return subprocess.run(
        command, cwd=ROOT, check=True, stdout=subprocess.PIPE, text=True
    ).stdout


def git(*args: str) -> str:
    return output("git", *args)


def files() -> list[str]:
    """What git tracks or would add. A worktree inside this one is listed as a folder."""
    names = git("ls-files", "-z", "--cached", "--others", "--exclude-standard")
    return [name for name in names.split("\0") if name and not name.endswith("/")]


def readable() -> dict[str, str]:
    """The text files the text rules read, by path."""
    texts = {}
    for name in files():
        if name.startswith(("LICENSES/", "scripts/repo_rules.py")) or name.endswith(
            (".json", ".lock")
        ):
            continue
        try:
            texts[name] = (ROOT / name).read_text(encoding="utf-8")
        except (FileNotFoundError, UnicodeDecodeError):
            continue
    return texts


def at(name: str, text: str, position: int) -> str:
    return f"{name}:{text.count(chr(10), 0, position) + 1}"


def find(pattern: re.Pattern[str], name: str, text: str):
    """Where the pattern matches, for what can span lines."""
    return [at(name, text, match.start()) for match in pattern.finditer(text)]


def text_rules(texts: dict[str, str]):
    pinned = {digest for name in PINS for digest in DIGEST.findall(texts[name])}
    for name, text in texts.items():
        markdown = name.endswith(".md")
        for number, line in enumerate(text.splitlines(), 1):
            where = f"{name}:{number}"
            comment = COMMENT.search(line)
            prose = line if markdown else comment[0] if comment else ""
            hosts = {*URL_HOST.findall(line), *BARE_HOST.findall(prose)}
            for host in sorted(hosts - HOSTS):
                yield f"{where}: host {host} is not in HOSTS of scripts/repo_rules.py"
            for repository in REPOSITORY.findall(line):
                if repository not in REPOSITORIES:
                    yield f"{where}: repository {repository} is not in REPOSITORIES of scripts/repo_rules.py"
            if found := PRIVATE.search(line):
                yield f"{where}: private address or home directory {found[0]!r}"
            for path in sorted(set(REPO_PATH.findall(line))):
                if not (ROOT / path).exists():
                    yield f"{where}: {path} does not exist"
            if markdown:
                for target in LINK.findall(line):
                    if not (ROOT / name).parent.joinpath(target).exists():
                        yield f"{where}: the link to {target} is broken"
            elif HISTORY.search(prose) and "NOTICE" not in line:
                yield f"{where}: comments say what the code does, not where it came from"
            if markdown or name == "NOTICE":
                for digest in DIGEST.findall(line):
                    if digest not in pinned:
                        yield (
                            f"{where}: sha256 {digest[:12]} is in none of {', '.join(PINS)};"
                            " a sha256 that changes there changes here too"
                        )
            if not name.endswith((".md", ".py", ".rs")) and OVERRIDES.search(line):
                yield f"{where}: this can switch the lints off; their policy is in Cargo.toml"
            if name.startswith(".github/") and (action := UNPINNED.search(line)):
                yield f"{where}: pin {action[1]} to a full commit id"
        if text.startswith("#!/") and not name.endswith((".py", ".sh")):
            yield f"{name}:1: name it .sh or .py, or scripts/check.sh does not lint it"
        if name.endswith(".rs"):
            for where in find(SILENCED, name, text):
                yield (
                    f"{where}: #[allow] and #[expect] are not used here;"
                    " fix the finding, or change the policy in Cargo.toml"
                )
        if name.startswith("vbt/src/tracker/"):
            for where in find(TRACKER_IO, name, text):
                yield f"{where}: the tracker does no I/O; put it behind one of its traits"


def crate_rules(texts: dict[str, str]):
    metadata = json.loads(
        output("cargo", "metadata", "--no-deps", "--locked", "--format-version=1")
    )
    manifests = {"Cargo.toml"}
    for package in metadata["packages"]:
        manifest = os.path.relpath(package["manifest_path"], ROOT)
        manifests.add(manifest)
        if not re.search(
            r"^\[lints\]\nworkspace = true$", texts.get(manifest, ""), re.MULTILINE
        ):
            yield f"{manifest}:1: add [lints] workspace = true"
        folder = manifest.removesuffix("Cargo.toml")
        code = {
            name
            for name in texts
            if name.startswith(folder)
            and name.endswith(".rs")
            and not HELPER_CODE.match(name.removeprefix(folder))
        }
        for target in package["targets"]:
            if HELPERS.isdisjoint(target["kind"]):
                root = os.path.relpath(target["src_path"], ROOT)
                code.add(root)
                if ROOT_ATTRIBUTES not in texts.get(root, ""):
                    yield f"{root}:1: a crate root starts with ROOT_ATTRIBUTES of scripts/repo_rules.py"
        for name in sorted(code - CLIS):
            text = texts.get(name, "")
            for where in find(PRINTS, name, text):
                yield f"{where}: log with tracing"
            if name != "vbt/src/main.rs":
                for where in find(STREAMS, name, text):
                    yield f"{where}: only a program's own output goes to stdout"
    for name in sorted(texts):
        if Path(name).name == "Cargo.toml" and name not in manifests:
            yield f"{name}:1: is not in the workspace of Cargo.toml, so nothing checks it"
    for where in find(NOT_PIXELS, VISION, texts[VISION]):
        yield f"{where}: vision holds pixel code only"
    if not re.search(r'^channel = "\d+\.\d+\.\d+"$', texts[TOOLCHAIN], re.MULTILINE):
        yield f"{TOOLCHAIN}:1: pin the channel to a full version, because lints change between releases"

    decode = re.search(r"\bDECODE_VF: &str =[^;]*;", texts[STREAM])
    built = re.search(r"--enable-filter=([\w,]+)", texts[FFMPEG])
    if not decode or not built:
        yield f"{STREAM}:1: no DECODE_VF here, or no --enable-filter in {FFMPEG}, to compare"
        return
    used = set(re.findall(r'[",](?:\\\s+)?([a-z]\w*)(?=[=,"])', decode[0]))
    if missing := used - set(built[1].split(",")):
        where = at(FFMPEG, texts[FFMPEG], built.start())
        yield f"{where}: the ffmpeg build lacks the filters {sorted(missing)} of DECODE_VF"


def tables(text: str):
    """The place of each `## ` section of ASSETS, and the rows of its table with theirs."""
    sections, rows = {}, []
    for number, line in enumerate(text.splitlines(), 1):
        where = f"{ASSETS}:{number}"
        if line.startswith("## "):
            rows = []
            sections[line[3:].strip()] = (where, rows)
        elif line.startswith("|"):
            cells = line.strip().removeprefix("|").removesuffix("|").split("|")
            rows.append((where, [cell.strip(" `") for cell in cells]))
    return {name: (where, rows[2:]) for name, (where, rows) in sections.items()}


def asset_rules(texts: dict[str, str]):
    sections = tables(texts[ASSETS])
    for _, table in sections.values():
        for where, row in table:
            sourced = len(row) == 4 and all(row[2:])
            if not sourced and " ".join(row[:2]).strip() not in UNRECORDED:
                yield f"{where}: {row[0]} needs its four cells, broadcast and source filled in"

    recognizer = {ASSETS, *(f"assets/recognizer/{name}" for name in sections)}
    glyphs = {}
    for name in files():
        if glyph := re.fullmatch(r"assets/glyphs/\d/score[LR](\d{5})_\d\.png", name):
            glyphs[name] = glyph[1]
        elif name.startswith("assets/") and name not in recognizer:
            yield f"{name}: has no section in {ASSETS}"
        elif re.search(r"\.(?:jpe?g|mp4|png|rgb|ts|webp)$", name):
            yield f"{name}: test images go in the test data archive (scripts/fetch-testdata.sh)"
    # The number of files makes every new glyph change its row, or add one.
    for where, (span, *cells) in sections.get("glyphs", ("", []))[1]:
        first, _, last = span.partition("-")
        covered = [name for name in glyphs if first <= glyphs[name] <= (last or first)]
        if cells[:1] != [str(len(covered))]:
            yield f"{where}: {span} has {len(covered)} glyphs, not {cells[0] if cells else 'none'}"
        for name in covered:
            del glyphs[name]
    for name, second in glyphs.items():
        yield f"{name}: no row under `## glyphs` in {ASSETS} covers second {second}"

    strips, pauses = Path(STRIPS).name, Path(PAUSES).name
    strip_where, strip_rows = sections.get(strips, (f"{ASSETS}:1", []))
    pause_where, pause_rows = sections.get(pauses, (f"{ASSETS}:1", []))
    maps = set(json.loads((ROOT / STRIPS).read_text(encoding="utf-8"))["maps"])
    lexicon = re.search(r"\bconst MAP_NAMES\b[^;]*;[^;]*;", texts[LEXICON])
    listed = set(re.findall(r'\("[A-Z]+", "(\w+)"\)', lexicon[0] if lexicon else ""))
    if maps != listed:
        where = at(LEXICON, texts[LEXICON], lexicon.start() if lexicon else 0)
        yield f"{where}: MAP_NAMES and {strips} differ: {sorted(maps ^ listed)}"
    sourced = {name.strip() for _, row in strip_rows for name in row[0].split(",")}
    if maps != sourced:
        yield f"{strip_where}: this table and {strips} differ: {sorted(maps ^ sourced)}"
    phrases = json.loads((ROOT / PAUSES).read_text(encoding="utf-8"))["phrases"]
    held = {(phrase["text"], phrase.get("region") or "header") for phrase in phrases}
    sourced = {tuple(row[:2]) for _, row in pause_rows}
    if held != sourced:
        yield f"{pause_where}: this table and {pauses} differ: {sorted(held ^ sourced)}"
    for phrase in phrases:
        where = f"{PAUSES}:1: {phrase['text']}"
        for doc in ("README.md", "docs/ledger.md"):
            if f"`{phrase['kind']}`" not in texts[doc]:
                yield f"{where}: kind {phrase['kind']!r} is not in {doc}"
        if any(value not in (0, 1) for row in phrase["rows"] for value in row):
            yield f"{where}: is not binary"


def attribution(source: str, text: str):
    for number, line in enumerate(text.splitlines(), 1):
        if ATTRIBUTION.match(line):
            yield f"{source}:{number}: AI attribution line {line.strip()!r}"


def added(pattern: re.Pattern[str], diff: list[str]) -> set[str]:
    """What the pattern finds in the lines a diff adds and in none that it removes."""
    new, old = (
        {found for line in diff if line[:1] == sign for found in pattern.findall(line)}
        for sign in "+-"
    )
    return new - old


def commit_rules(base: str):
    try:
        git("rev-parse", "--verify", "--quiet", f"{base}^{{commit}}")
    except subprocess.CalledProcessError:
        yield f"BASE {base!r} is not a commit in this clone; fetch it, or name another"
        return
    commits = (
        git("rev-list", f"{base}..HEAD").split()
        or git("rev-list", "-1", "HEAD").split()
    )
    is_push = os.environ.get("GITHUB_EVENT_NAME") == "push"
    # A push to master can bring several pull requests.
    if len(commits) > 1 and not is_push:
        yield (
            f"{len(commits)} commits after {base}; a pull request is one commit, amended as it changes."
            " On a stacked branch set BASE to the branch below"
        )
    for commit in commits:
        parents = git("log", "-1", "--format=%P", commit).split()
        message = git("log", "-1", "--format=%B", commit)
        source = f"commit {commit[:12]}"
        subject = message.split("\n", 1)[0]
        if len(parents) > 1 and not is_push:
            yield f"{source}:1: merge commits are not allowed in a pull request"
        elif not SUBJECT.match(subject) and not (
            is_push and len(parents) > 1 and MERGE_SUBJECT.match(subject)
        ):
            yield f"{source}:1: {subject!r} is not a conventional-commit subject"
        yield from attribution(source, message)
    # The asset host's folders are immutable, so that old commits still build.
    for name in PINS:
        diff = git("diff", f"{base}...HEAD", "--", name).splitlines()
        digests = added(DIGEST, diff)
        if digests and not added(re.compile(r"https://\S+"), diff):
            text = git("show", f"HEAD:{name}")
            where = at(name, text, text.find(min(digests)))
            yield f"{where}: the sha256 changed but its URL did not; publish under a new version folder"


def main() -> None:
    if len(sys.argv) > 1:
        problems = list(commit_rules(sys.argv[1]))
    elif not (
        problems := [
            f"{name}:1: is missing, and scripts/repo_rules.py reads it; change its path there"
            for name in READS
            if not (ROOT / name).is_file()
        ]
    ):
        texts = readable()
        problems = [*text_rules(texts), *crate_rules(texts), *asset_rules(texts)]
    for problem in problems:
        print(problem)
    sys.exit(bool(problems))


if __name__ == "__main__":
    main()
