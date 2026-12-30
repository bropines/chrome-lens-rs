"""Point the Homebrew formula at a newly published chrome-lens-rs release.

Called by .github/workflows/release.yml after all platform archives and .sha256
files are uploaded to GitHub Releases.

    python3 scripts/bump_tap_formula.py v0.6.0 tap/Formula/chrome-lens-ocr.rb
"""

import re
import sys
import urllib.request

REPO = "bropines/chrome-lens-rs"
TARGETS = (
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
)


def published_sha256(base: str, archive_name: str) -> str:
    url = f"{base}/{archive_name}.sha256"
    with urllib.request.urlopen(url, timeout=30) as response:
        body = response.read().decode("utf-8", "replace")
    match = re.search(r"[0-9a-fA-F]{64}", body)
    if not match:
        raise SystemExit(f"No SHA-256 in {url}: {body!r}")
    return match.group(0).lower()


def bump(text: str, tag: str, base: str) -> str:
    version = tag.lstrip("v")

    for target in TARGETS:
        archive_name = f"chrome_lens_ocr-{tag}-{target}.tar.gz"
        digest = published_sha256(base, archive_name)
        print(f"{archive_name} -> {digest}")

        pattern = re.compile(
            r'(url ")[^"]*'
            + re.escape(target)
            + r'\.tar\.gz("\s*\n\s*sha256 ")[0-9a-f]{64}(")'
        )
        text, count = pattern.subn(
            lambda m: f"{m.group(1)}{base}/{archive_name}{m.group(2)}{digest}{m.group(3)}",
            text,
        )
        if count != 1:
            raise SystemExit(
                f"Expected one url+sha256 pair for {target}, found {count}"
            )

    text, count = re.subn(r'(\n  version ")[^"]*(")', rf"\g<1>{version}\g<2>", text)
    if count > 1:
        raise SystemExit("More than one version line; refusing to guess")
    return text


def main() -> None:
    if len(sys.argv) != 3:
        raise SystemExit(__doc__)
    tag, path = sys.argv[1], sys.argv[2]
    base = f"https://github.com/{REPO}/releases/download/{tag}"

    with open(path, encoding="utf-8") as f:
        original = f.read()

    updated = bump(original, tag, base)
    if updated == original:
        print("Formula already current.")
        return
    with open(path, "w", encoding="utf-8") as f:
        f.write(updated)
    print(f"Updated {path} to {tag}")


if __name__ == "__main__":
    main()
