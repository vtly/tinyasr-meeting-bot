telemost-bot для Windows 10 x64 — портативный бот для Яндекс Телемоста (TinyASR)

Запуск без параметров (двойной клик по telemost-bot.exe):
  бот спросит ссылку на встречу и имя, подключится гостем, запишет звук и расшифрует
  речь по спикерам. Результат: sessions\<дата>_<номер встречи>\transcript.md

Запуск из командной строки:
  telemost-bot.exe run "https://telemost.yandex.ru/j/НОМЕР" --name "Бот-секретарь"
  telemost-bot.exe transcribe sessions\<каталог сессии>
  telemost-bot.exe doctor
  telemost-bot.exe --help

Что нужно: Windows 10 x64 и установленный Microsoft Edge (есть в Windows 10 по умолчанию)
или Google Chrome. Модели TinyASR (ru/en/uk) уже встроены в exe, интернет нужен только
для самого сайта Телемоста. Ничего устанавливать не нужно; каталог sessions создаётся
в текущей папке запуска.

Остановить запись досрочно: Ctrl+C (бот сохранит сессию и расшифрует записанное).

Запись разговоров допускается только с согласия участников. Лицензия: GPL-3.0-or-later
(см. LICENSE.txt). TinyASR: https://github.com/dkaraush/tinyasr
