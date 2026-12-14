"""Print a [[variants]] block that loads every section file in a directory except the ones you drop.

Usage: python3 make_variant.py ID "NAME" [SECTION ...] [--dir prompt] [--base 00-base] [--model MODEL] >> suite.toml
Example: python3 make_variant.py minus_brevity "- 04 brevity cap" 04-brevity
Sections are file names without .md. The base file is used as system_prompt_file; every other .md becomes a skill.
"""

import argparse
import sys
from pathlib import Path


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("id")
    ap.add_argument("name")
    ap.add_argument("drop", nargs="*")
    ap.add_argument("--dir", default="prompt")
    ap.add_argument("--base", default="00-base")
    ap.add_argument("--model", default="anthropic/claude-haiku-5.5")
    a = ap.parse_args()
    sections = sorted(p.stem for p in Path(a.dir).glob("*.md") if p.stem != a.base)
    unknown = [d for d in a.drop if d not in sections]
    if unknown:
        print(f"no such section in {a.dir}/: {', '.join(unknown)}", file=sys.stderr)
        return 2
    keep = [s for s in sections if s not in a.drop]
    print("[[variants]]")
    print(f'id = "{a.id}"')
    print(f'name = "{a.name}"')
    print(f'model = "{a.model}"')
    print(f'system_prompt_file = "{a.dir}/{a.base}.md"')
    print("skills = [")
    for s in keep:
        print(f'  "{a.dir}/{s}.md",')
    print("]")
    print()
    return 0


if __name__ == "__main__":
    sys.exit(main())
