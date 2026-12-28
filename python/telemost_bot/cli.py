"""Командная строка бота: run (записать встречу и расшифровать), transcribe (расшифровать сессию), doctor."""

from __future__ import annotations

import argparse
import json
import os
import shutil
import signal
import subprocess
import sys
from pathlib import Path
from typing import List, Optional

PROJECT_ROOT = Path(__file__).resolve().parents[2]
JOIN_SCRIPT = PROJECT_ROOT / "bot" / "join.mjs"


def default_model_dir() -> Path:
    return Path(os.environ.get("TELEMOST_BOT_MODELS", str(PROJECT_ROOT / "models")))


def default_sessions_dir() -> Path:
    return Path(os.environ.get("TELEMOST_BOT_SESSIONS", str(PROJECT_ROOT / "sessions")))


def _say(msg: str) -> None:
    print(msg, flush=True)


def _transcribe_options_from_args(args):
    from .pipeline import TranscribeOptions

    return TranscribeOptions(
        model_dir=Path(args.model_dir) if args.model_dir else default_model_dir(),
        pack=args.pack,
        lang=args.lang,
        beam=args.beam,
        threads=args.threads,
        merge_gap=args.merge_gap,
        context=args.context,
        out_md=Path(args.out) if getattr(args, "out", None) else None,
    )


def _print_result(result) -> None:
    from .transcript import format_duration

    _say("")
    _say(f"Готово. Длительность: {format_duration(result.duration_sec)}, язык: {result.lang}, спикеров: {len(result.speakers)}")
    if result.speakers:
        _say(f"Спикеры: {', '.join(result.speakers)}")
    _say(f"Расшифровка (Markdown): {getattr(result, 'markdown_path', result.session_dir / 'transcript.md')}")
    _say(f"Машинный формат (JSON): {getattr(result, 'json_path', result.session_dir / 'transcript.json')}")
    for w in result.warnings:
        _say(f"Примечание: {w}")


def cmd_run(args: argparse.Namespace) -> int:
    from .pipeline import transcribe_session
    from .session import SessionError
    from .tinyasr import TinyAsrError

    node = shutil.which("node")
    if not node:
        print("Не найден node. Установите Node.js 18+ и выполните npm install в каталоге проекта.", file=sys.stderr)
        return 1
    if not JOIN_SCRIPT.exists():
        print(f"Не найден скрипт записи: {JOIN_SCRIPT}", file=sys.stderr)
        return 1

    sessions_dir = Path(args.sessions_dir) if args.sessions_dir else default_sessions_dir()
    cmd: List[str] = [
        node,
        str(JOIN_SCRIPT),
        "--url",
        args.url,
        "--name",
        args.name,
        "--out-dir",
        str(sessions_dir),
        "--browser",
        args.browser,
        "--max-duration",
        str(args.max_duration),
        "--alone-timeout",
        str(args.alone_timeout),
        "--empty-timeout",
        str(args.empty_timeout),
        "--waiting-room-timeout",
        str(args.waiting_room_timeout),
        "--join-timeout",
        str(args.join_timeout),
    ]
    if args.headed:
        cmd.append("--headed")
    if args.debug:
        cmd.append("--debug")
    if getattr(args, "allow_local", False):
        cmd.append("--allow-local")

    _say(f"Подключаемся к встрече: {args.url}")
    _say("(Ctrl+C — остановить запись и расшифровать то, что уже записано)")
    # Запись запускаем в отдельной сессии (своей группе процессов): Ctrl+C в терминале получит только
    # этот процесс, а он перешлёт SIGINT записи ровно один раз — иначе Chromium и node получили бы
    # сигнал дважды (от терминала и от нас) и не успели бы штатно сохранить сессию.
    proc = subprocess.Popen(
        cmd,
        cwd=str(PROJECT_ROOT),
        stdout=subprocess.PIPE,
        stderr=None,  # логи записи идут напрямую в терминал
        text=True,
        bufsize=1,
        start_new_session=True,
    )
    # Ctrl+C останавливает запись, а не весь процесс: пересылаем SIGINT процессу записи
    # (он штатно завершает сессию) и дожидаемся его, чтобы затем расшифровать записанное.
    forwarded = 0
    while True:
        try:
            rc = proc.wait(timeout=0.5)
            break
        except KeyboardInterrupt:
            forwarded += 1
            if forwarded == 1:
                _say("\nОстанавливаем запись и расшифровываем то, что уже записано…")
            try:
                proc.send_signal(signal.SIGINT)
            except ProcessLookupError:
                pass
            continue
        except Exception:
            rc = proc.poll()
            if rc is not None:
                break

    stdout = proc.stdout.read() if proc.stdout else ""
    payload = None
    for line in stdout.splitlines():
        line = line.strip()
        if line.startswith("{") and line.endswith("}"):
            try:
                payload = json.loads(line)
                break
            except json.JSONDecodeError:
                continue

    if not payload:
        print("Скрипт записи не вернул результат.", file=sys.stderr)
        return rc or 1

    if payload.get("error"):
        print(f"Запись не удалась: {payload['error']}", file=sys.stderr)
        if args.no_transcribe or not payload.get("sessionDir"):
            return rc or 2

    session_dir = payload.get("sessionDir")
    if not session_dir:
        return rc or 1
    if args.no_transcribe:
        _say(f"Сессия сохранена: {session_dir}")
        return 0 if rc == 0 else (rc or 0)

    meta = payload.get("meta") or {}
    tracks = meta.get("tracks") or []
    if not tracks:
        print("Аудио не записано (никто не говорил или бот не подключился) — расшифровывать нечего.", file=sys.stderr)
        return rc or 2

    _say("")
    _say("Расшифровываем запись (TinyASR)…")
    try:
        result = transcribe_session(session_dir, _transcribe_options_from_args(args), progress=_say)
    except (TinyAsrError, SessionError) as exc:
        print(f"Ошибка расшифровки: {exc}", file=sys.stderr)
        return 1
    _print_result(result)
    return 0


def cmd_transcribe(args: argparse.Namespace) -> int:
    from .pipeline import transcribe_session
    from .session import SessionError
    from .tinyasr import TinyAsrError

    try:
        result = transcribe_session(Path(args.session_dir), _transcribe_options_from_args(args), progress=_say)
    except (TinyAsrError, SessionError, FileNotFoundError) as exc:
        print(f"Ошибка расшифровки: {exc}", file=sys.stderr)
        return 1
    _print_result(result)
    return 0


def cmd_doctor(args: argparse.Namespace) -> int:
    from . import tinyasr
    from .pipeline import resolve_model_files

    ok = True

    def report(name: str, good: bool, detail: str, hint: str = "") -> None:
        nonlocal ok
        mark = "OK  " if good else "FAIL"
        _say(f"[{mark}] {name}: {detail}")
        if not good:
            ok = False
            if hint:
                _say(f"       → {hint}")

    node = shutil.which("node")
    report("Node.js", bool(node), node or "не найден", "установите Node.js 18+")
    if node:
        try:
            ver = subprocess.run([node, "--version"], capture_output=True, text=True, timeout=10).stdout.strip()
            report("Node.js версия", True, ver)
        except Exception as exc:
            report("Node.js версия", False, str(exc))
        try:
            probe = subprocess.run(
                [node, "-e", "import('playwright').then(({chromium}) => console.log(chromium.executablePath()))"],
                cwd=str(PROJECT_ROOT),
                capture_output=True,
                text=True,
                timeout=30,
            )
            exe = (probe.stdout or "").strip().splitlines()[-1] if probe.stdout.strip() else ""
            good = probe.returncode == 0 and bool(exe) and Path(exe).exists()
            report(
                "Playwright Chromium",
                good,
                exe if good else (probe.stderr.strip() or exe or "не найден"),
                "выполните: npm install && npx playwright install chromium",
            )
        except Exception as exc:
            report("Playwright Chromium", False, str(exc), "выполните: npm install && npx playwright install chromium")

    try:
        lib = tinyasr.load_library(args.lib)
        ver = tinyasr.library_version(lib)
        report("libtinyasr", ver == tinyasr.EXPECTED_ABI_VERSION, f"{tinyasr.default_lib_path()} (ABI {ver})", "выполните: scripts/build_tinyasr.sh")
    except Exception as exc:
        report("libtinyasr", False, str(exc), "выполните: scripts/build_tinyasr.sh")

    try:
        model_dir = Path(args.model_dir) if args.model_dir else default_model_dir()
        files = resolve_model_files(model_dir, args.pack)
        report("Модель TinyASR", True, f"{files.pack} ({files.asr}), VAD: {files.vad.name}, tinypar: {'да' if files.para else 'нет'}, tinylid: {'да' if files.lid else 'нет'}")
    except Exception as exc:
        report("Модель TinyASR", False, str(exc), "выполните: scripts/download_models.sh")

    try:
        import numpy

        report("Python / numpy", True, f"{sys.version.split()[0]} / numpy {numpy.__version__}")
    except Exception as exc:
        report("Python / numpy", False, str(exc), "выполните: pip install numpy")

    _say("")
    _say("Всё готово к работе." if ok else "Есть проблемы — смотрите подсказки выше.")
    return 0 if ok else 1


def _add_transcribe_options(p: argparse.ArgumentParser, with_out: bool) -> None:
    p.add_argument("--model-dir", default=None, help="каталог с моделями TinyASR (по умолчанию ./models)")
    p.add_argument("--pack", default=None, help="имя модели без .tzf (по умолчанию единственная в каталоге или en-ru-uk)")
    p.add_argument("--lang", default="auto", help="язык распознавания (ru, en, uk, …) или auto — определить по звуку")
    p.add_argument("--beam", type=int, default=4, help="ширина лучевого поиска (по умолчанию 4; 1 — жадно и быстрее)")
    p.add_argument("--threads", type=int, default=None, help="потоков для распознавания (по умолчанию min(4, ядра))")
    p.add_argument("--merge-gap", type=float, default=15.0, help="склеивать реплики одного спикера с паузой до N секунд")
    p.add_argument("--context", default=None, help="текст-подсказка для распознавания (термины, имена, названия)")
    if with_out:
        p.add_argument("--out", default=None, help="куда записать transcript.md (по умолчанию в каталог сессии)")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="telemost-bot",
        description="Бот для Яндекс Телемоста: подключается по ссылке, записывает встречу, распознаёт речь по спикерам моделью TinyASR и сохраняет расшифровку в Markdown.",
    )
    sub = parser.add_subparsers(dest="command", required=True)

    run_p = sub.add_parser("run", help="подключиться к встрече, записать и расшифровать")
    run_p.add_argument("url", help="ссылка на встречу (https://telemost.yandex.ru/j/...)")
    run_p.add_argument("--name", default="Бот-секретарь", help="имя бота во встрече")
    run_p.add_argument("--sessions-dir", default=None, help="каталог для сессий (по умолчанию ./sessions)")
    run_p.add_argument("--headed", action="store_true", help="показывать окно браузера (удобно для отладки)")
    run_p.add_argument("--debug", action="store_true", help="скриншоты и дамп кнопок при отладке")
    run_p.add_argument("--browser", choices=["chromium", "chrome"], default="chromium", help="браузер: встроенный Chromium Playwright или системный Chrome")
    run_p.add_argument("--max-duration", type=int, default=6 * 3600, help="максимальная длительность записи, сек")
    run_p.add_argument("--alone-timeout", type=int, default=45, help="остановиться, если все участники вышли (сек)")
    run_p.add_argument("--empty-timeout", type=int, default=600, help="сколько ждать первых участников (сек)")
    run_p.add_argument("--waiting-room-timeout", type=int, default=300, help="сколько ждать входа из зала ожидания (сек)")
    run_p.add_argument("--join-timeout", type=int, default=60, help="сколько ждать появления экрана подключения (сек)")
    run_p.add_argument("--no-transcribe", action="store_true", help="только записать, без расшифровки")
    run_p.add_argument("--allow-local", action="store_true", help=argparse.SUPPRESS)  # мок-Телемост на localhost (тесты)
    _add_transcribe_options(run_p, with_out=True)
    run_p.set_defaults(func=cmd_run)

    tr_p = sub.add_parser("transcribe", help="расшифровать уже записанную сессию")
    tr_p.add_argument("session_dir", help="каталог сессии (sessions/<...>)")
    _add_transcribe_options(tr_p, with_out=True)
    tr_p.set_defaults(func=cmd_transcribe)

    doc_p = sub.add_parser("doctor", help="проверить окружение: Node.js, Playwright, libtinyasr, модели")
    doc_p.add_argument("--model-dir", default=None)
    doc_p.add_argument("--pack", default=None)
    doc_p.add_argument("--lib", default=None, help="путь к libtinyasr (по умолчанию vendor/libtinyasr.*)")
    doc_p.set_defaults(func=cmd_doctor)
    return parser


def main(argv: Optional[List[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    return int(args.func(args) or 0)


if __name__ == "__main__":
    raise SystemExit(main())
