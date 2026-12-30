"""Проверяет перед выпуском, что в программе записан верный выпуск сервера.

По нему клиент советует обновить образ (crates/clipwire-agent/src/server_release.rs).
Если у тега есть метка recommended и сервер менялся, там должна стоять версия
этого тега: иначе подсказка о новом образе не появится ни у кого.

Запуск в репозитории со всеми тегами: python3 server_release.py --tag v0.15.0
Проверка: python3 server_release.py --self-test
"""

import re
import subprocess
import sys

from latest_json import parse_recommended

SOURCE = "crates/clipwire-agent/src/server_release.rs"
SERVER = ["crates/clipwire-server", "crates/clipwire-core/src/proto.rs"]


def recorded(source):
    m = re.search(r'pub const VERSION: &str = "([^"]+)";', source)
    if not m:
        raise SystemExit(f"в {SOURCE} нет VERSION")
    return m.group(1)


def problem(version, recommended, changed, written):
    """Что не так, или None."""
    if recommended and changed and written != version:
        return (
            f"в {version} менялся сервер, а в {SOURCE} записан {written}: "
            "поправьте VERSION и причину и поставьте тег заново"
        )
    return None


def git(*args):
    return subprocess.run(["git", *args], check=True, capture_output=True, encoding="utf-8").stdout


def self_test():
    assert recorded('x\npub const VERSION: &str = "0.13.0";\n') == "0.13.0"
    assert problem("0.13.0", True, True, "0.13.0") is None
    assert "0.12.0" in problem("0.13.0", True, True, "0.12.0")
    # Сервер не менялся, или правка в нём не стоит обновления.
    assert problem("0.14.0", True, False, "0.13.0") is None
    assert problem("0.14.0", False, True, "0.13.0") is None
    print("ok")


def main():
    if sys.argv[1:] == ["--self-test"]:
        self_test()
        return
    if len(sys.argv) != 3 or sys.argv[1] != "--tag":
        raise SystemExit(__doc__)
    tag = sys.argv[2]
    previous = git("describe", "--tags", "--abbrev=0", "--match", "v*", f"{tag}^").strip()
    changed = bool(git("diff", "--name-only", previous, tag, "--", *SERVER).strip())
    recommended = parse_recommended(git("tag", "-l", "--format=%(contents)", tag)) is not None
    written = recorded(git("show", f"{tag}:{SOURCE}"))
    print(f"{previous} → {tag}: сервер менялся: {changed}, recommended: {recommended}, записан {written}")
    if changed and not recommended:
        print(f"::warning::в {tag} менялся сервер, а метки recommended нет")
    error = problem(tag.removeprefix("v"), recommended, changed, written)
    if error:
        raise SystemExit(f"::error::{error}")


if __name__ == "__main__":
    main()
