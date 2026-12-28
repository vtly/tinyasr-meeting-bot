// TelemostBotApp — нативная графическая оболочка (SwiftUI) для telemost-bot на macOS.
// Сама логика (подключение к Телемосту через CDP, запись, TinyASR) живёт в Rust-бинарнике
// telemost-bot, лежащем рядом в Contents/MacOS; приложение запускает его как дочерний процесс
// и показывает журнал работы, статус и результат.

import SwiftUI
import AppKit

/// Отладочный вывод GUI в stderr при TELEMOST_BOT_GUI_DEBUG=1 (помогает в smoke-тестах и при проблемах запуска).
func guiDebug(_ message: String) {
    if ProcessInfo.processInfo.environment["TELEMOST_BOT_GUI_DEBUG"] == "1" {
        FileHandle.standardError.write(("[gui] " + message + "\n").data(using: .utf8)!)
    }
}

final class BotRunner: ObservableObject {
    @Published var url: String = ""
    @Published var botName: String = "Бот-секретарь"
    @Published var logText: String = ""
    @Published var running: Bool = false
    @Published var stopping: Bool = false
    @Published var status: String = "Готов к работе"
    @Published var elapsed: Int = 0
    @Published var transcriptPath: String? = nil
    @Published var jsonPath: String? = nil
    @Published var errorMessage: String? = nil
    @Published var sessionsDir: String {
        didSet { UserDefaults.standard.set(sessionsDir, forKey: "sessionsDir") }
    }

    private var process: Process?
    private var pipe: Pipe?
    private var timer: Timer?
    private var startedAt: Date?
    private let maxLogChars = 250_000

    init() {
        let saved = UserDefaults.standard.string(forKey: "sessionsDir")
        // TELEMOST_BOT_GUI_SESSIONS_DIR — переопределение папки записей (удобно для тестов и скриптов).
        if let envDir = ProcessInfo.processInfo.environment["TELEMOST_BOT_GUI_SESSIONS_DIR"], !envDir.isEmpty {
            sessionsDir = envDir
        } else {
            sessionsDir = (saved?.isEmpty == false) ? saved! : BotRunner.defaultSessionsDir()
        }
    }

    static func defaultSessionsDir() -> String {
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first
            ?? URL(fileURLWithPath: NSHomeDirectory())
        return docs.appendingPathComponent("Телемост-бот").path
    }

    /// Путь к Rust-бинарнику telemost-bot: рядом с GUI-исполняемым файлом внутри .app
    /// (или переменная TELEMOST_BOT_HELPER для отладки).
    static func helperPath() -> String? {
        if let env = ProcessInfo.processInfo.environment["TELEMOST_BOT_HELPER"],
           FileManager.default.isExecutableFile(atPath: env) {
            return env
        }
        if let exe = Bundle.main.executableURL?.deletingLastPathComponent().appendingPathComponent("telemost-bot").path,
           FileManager.default.isExecutableFile(atPath: exe) {
            return exe
        }
        guiDebug("helper telemost-bot не найден рядом с \(Bundle.main.executableURL?.path ?? "?")")
        return nil
    }

    static func formatElapsed(_ seconds: Int) -> String {
        let s = max(0, seconds)
        let h = s / 3600, m = (s % 3600) / 60, sec = s % 60
        return h > 0 ? String(format: "%d:%02d:%02d", h, m, sec) : String(format: "%02d:%02d", m, sec)
    }

    // MARK: - Действия пользователя

    func pasteLink() {
        if let s = NSPasteboard.general.string(forType: .string) {
            url = s.trimmingCharacters(in: .whitespacesAndNewlines)
            errorMessage = nil
        }
    }

    func chooseSessionsFolder() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.canCreateDirectories = true
        panel.allowsMultipleSelection = false
        panel.directoryURL = URL(fileURLWithPath: (sessionsDir as NSString).expandingTildeInPath)
        panel.prompt = "Выбрать"
        panel.message = "Куда сохранять записи и расшифровки встреч"
        if panel.runModal() == .OK, let chosen = panel.url {
            sessionsDir = chosen.path
        }
    }

    func start() {
        guard !running else { return }
        errorMessage = nil
        transcriptPath = nil
        jsonPath = nil
        let link = url.trimmingCharacters(in: .whitespacesAndNewlines)
        guard link.hasPrefix("http://") || link.hasPrefix("https://") else {
            errorMessage = "Вставьте ссылку на встречу Телемоста, начинающуюся с https://"
            return
        }
        let name = botName.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let helper = BotRunner.helperPath() else {
            errorMessage = "В приложении не найден исполняемый файл telemost-bot."
            guiDebug("start: helper не найден")
            return
        }
        guiDebug("start: link=\(link) helper=\(helper)")
        let dir = (sessionsDir as NSString).expandingTildeInPath
        do {
            try FileManager.default.createDirectory(atPath: dir, withIntermediateDirectories: true)
        } catch {
            errorMessage = "Не удалось создать папку записей \(dir): \(error.localizedDescription)"
            return
        }

        let p = Process()
        p.executableURL = URL(fileURLWithPath: helper)
        var args = [
            "run", link,
            "--name", name.isEmpty ? "Бот-секретарь" : name,
            "--sessions-dir", dir,
        ]
        // Дополнительные аргументы для ядра — для smoke-тестов (например, --allow-local для мок-Телемоста).
        if let extra = ProcessInfo.processInfo.environment["TELEMOST_BOT_GUI_EXTRA_ARGS"], !extra.isEmpty {
            args.append(contentsOf: extra.split(separator: " ").map(String.init))
        }
        p.arguments = args
        let outPipe = Pipe()
        p.standardOutput = outPipe
        p.standardError = outPipe
        p.standardInput = FileHandle.nullDevice
        outPipe.fileHandleForReading.readabilityHandler = { [weak self] handle in
            let data = handle.availableData
            if data.isEmpty { return }
            let text = String(decoding: data, as: UTF8.self)
            DispatchQueue.main.async { self?.appendLog(text) }
        }
        p.terminationHandler = { [weak self] proc in
            DispatchQueue.main.async { self?.finish(exitCode: proc.terminationStatus) }
        }
        do {
            try p.run()
        } catch {
            outPipe.fileHandleForReading.readabilityHandler = nil
            errorMessage = "Не удалось запустить telemost-bot: \(error.localizedDescription)"
            guiDebug("start: ошибка запуска процесса: \(error.localizedDescription)")
            return
        }
        guiDebug("start: процесс запущен pid=\(p.processIdentifier)")

        process = p
        pipe = outPipe
        running = true
        stopping = false
        startedAt = Date()
        elapsed = 0
        status = "Подключение к встрече…"
        logText = ""
        appendLog("=== Запуск: \(link) (имя: \(name.isEmpty ? "Бот-секретарь" : name)) ===\n")

        timer?.invalidate()
        timer = Timer.scheduledTimer(withTimeInterval: 1.0, repeats: true) { [weak self] _ in
            DispatchQueue.main.async {
                guard let self = self, let started = self.startedAt, self.running else { return }
                self.elapsed = Int(Date().timeIntervalSince(started))
            }
        }
    }

    /// Штатная остановка: SIGINT → бот дописывает сессию и расшифровывает записанное.
    func stop() {
        guard let p = process, p.isRunning, !stopping else { return }
        stopping = true
        status = "Останавливаем запись и расшифровываем…"
        appendLog("\n=== Остановка записи (Ctrl+C)… ===\n")
        p.interrupt()
    }

    /// Вызывается при закрытии приложения: если запись идёт — просим бота штатно завершиться.
    func terminateIfRunning() {
        if let p = process, p.isRunning {
            p.interrupt()
        }
    }

    // MARK: - Открытие результатов

    func openTranscript() {
        if let path = transcriptPath {
            NSWorkspace.shared.open(URL(fileURLWithPath: path))
        }
    }

    func revealTranscript() {
        if let path = transcriptPath {
            NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: path)])
        }
    }

    func openSessionsFolder() {
        let dir = (sessionsDir as NSString).expandingTildeInPath
        try? FileManager.default.createDirectory(atPath: dir, withIntermediateDirectories: true)
        NSWorkspace.shared.open(URL(fileURLWithPath: dir))
    }

    // MARK: - Обработка вывода процесса

    private func appendLog(_ text: String) {
        logText += text
        if logText.count > maxLogChars {
            logText = String(logText.suffix(maxLogChars))
        }
        if text.contains("Идёт запись") || text.contains("Подключились!") {
            if !stopping { status = "Идёт запись" }
        }
        if text.contains("Расшифровываем запись") {
            status = "Расшифровка записи…"
        }
        if text.contains("Запись остановлена") && !stopping {
            status = "Обработка результата…"
        }
        extractPaths()
    }

    private func valueAfter(_ marker: String) -> String? {
        guard let range = logText.range(of: marker, options: .backwards) else { return nil }
        let rest = logText[range.upperBound...]
        let line = rest.split(separator: "\n", maxSplits: 1, omittingEmptySubsequences: false).first.map(String.init) ?? ""
        let trimmed = line.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    private func extractPaths() {
        if let p = valueAfter("Расшифровка (Markdown): ") { transcriptPath = p }
        if let p = valueAfter("Машинный формат (JSON): ") { jsonPath = p }
    }

    private func finish(exitCode: Int32) {
        timer?.invalidate()
        timer = nil
        pipe?.fileHandleForReading.readabilityHandler = nil
        extractPaths()
        guiDebug("finish: exit=\(exitCode) transcript=\(transcriptPath ?? "нет")")
        running = false
        stopping = false
        process = nil
        pipe = nil
        if exitCode == 0 && transcriptPath != nil {
            status = "Готово — расшифровка сохранена"
        } else if exitCode == 0 {
            status = "Готово"
        } else if exitCode == 2 {
            status = "Запись не выполнена (см. журнал)"
            if errorMessage == nil { errorMessage = "Не удалось подключиться к встрече или записать звук — подробности в журнале ниже." }
        } else {
            status = "Завершено с ошибкой (код \(exitCode))"
            if errorMessage == nil { errorMessage = "Бот завершился с ошибкой — подробности в журнале ниже." }
        }
    }
}

struct ContentView: View {
    @ObservedObject var bot: BotRunner

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            VStack(alignment: .leading, spacing: 2) {
                Text("Телемост-бот").font(.title2).bold()
                Text("Подключается к встрече по ссылке, записывает звук и расшифровывает речь по спикерам (TinyASR).")
                    .font(.callout).foregroundColor(.secondary)
            }

            HStack(spacing: 8) {
                TextField("https://telemost.yandex.ru/j/…", text: $bot.url)
                    .textFieldStyle(RoundedBorderTextFieldStyle())
                    .disabled(bot.running)
                Button("Вставить") { bot.pasteLink() }
                    .disabled(bot.running)
            }

            HStack(spacing: 8) {
                Text("Имя бота:").frame(width: 78, alignment: .leading)
                TextField("Бот-секретарь", text: $bot.botName)
                    .textFieldStyle(RoundedBorderTextFieldStyle())
                    .disabled(bot.running)
            }

            HStack(spacing: 12) {
                if bot.running {
                    Button(bot.stopping ? "Останавливаем…" : "Остановить и расшифровать") { bot.stop() }
                        .disabled(bot.stopping)
                } else {
                    Button("Подключиться и записать") { bot.start() }
                        .keyboardShortcut(.defaultAction)
                        .disabled(bot.url.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
                if bot.running {
                    ProgressView().controlSize(.small)
                    Text(BotRunner.formatElapsed(bot.elapsed))
                        .font(.system(.callout, design: .monospaced))
                }
                Text(bot.status).font(.callout).foregroundColor(.secondary).lineLimit(1)
                Spacer()
            }

            if let err = bot.errorMessage {
                Text(err).font(.callout).foregroundColor(.red).fixedSize(horizontal: false, vertical: true)
            }

            if let path = bot.transcriptPath {
                HStack(spacing: 8) {
                    Image(systemName: "doc.text.fill").foregroundColor(.green)
                    Text("Расшифровка: \((path as NSString).lastPathComponent)").font(.callout).lineLimit(1).truncationMode(.middle)
                    Button("Открыть") { bot.openTranscript() }
                    Button("Показать в Finder") { bot.revealTranscript() }
                    Spacer()
                }
            }

            ScrollViewReader { proxy in
                ScrollView {
                    Text(bot.logText.isEmpty ? "Здесь появится журнал работы бота…" : bot.logText)
                        .font(.system(size: 11, design: .monospaced))
                        .foregroundColor(bot.logText.isEmpty ? .secondary : .primary)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(8)
                        .id("log-bottom")
                }
                .background(Color(NSColor.textBackgroundColor))
                .overlay(RoundedRectangle(cornerRadius: 6).stroke(Color.secondary.opacity(0.25)))
                .cornerRadius(6)
                .frame(minHeight: 220)
                .onChange(of: bot.logText) { _ in
                    proxy.scrollTo("log-bottom", anchor: .bottom)
                }
            }

            HStack(spacing: 8) {
                Button("Открыть папку записей") { bot.openSessionsFolder() }
                Button("Изменить папку…") { bot.chooseSessionsFolder() }.disabled(bot.running)
                Spacer()
                Text((bot.sessionsDir as NSString).abbreviatingWithTildeInPath)
                    .font(.caption).foregroundColor(.secondary)
                    .lineLimit(1).truncationMode(.middle)
            }
        }
        .padding(16)
        .frame(minWidth: 780, minHeight: 560)
    }
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    var onTerminate: (() -> Void)?
    func applicationWillTerminate(_ notification: Notification) {
        onTerminate?()
    }
    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        false
    }
}

@main
struct TelemostBotApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) var appDelegate
    @StateObject private var bot = BotRunner()

    var body: some Scene {
        WindowGroup("Телемост-бот") {
            ContentView(bot: bot)
                .onAppear {
                    appDelegate.onTerminate = { [weak bot] in bot?.terminateIfRunning() }
                    // Автозапуск для smoke-тестов: TELEMOST_BOT_GUI_AUTOSTART_URL=http://127.0.0.1:…/j/…
                    guiDebug("окно открыто, url=\(bot.url)")
                    if let auto = ProcessInfo.processInfo.environment["TELEMOST_BOT_GUI_AUTOSTART_URL"], !auto.isEmpty, bot.url.isEmpty {
                        bot.url = auto
                        bot.start()
                    }
                }
        }
        .commands {
            CommandGroup(replacing: .newItem) {}
            CommandMenu("Записи") {
                Button("Открыть папку записей") { bot.openSessionsFolder() }
                Button("Открыть последнюю расшифровку") { bot.openTranscript() }
                    .disabled(bot.transcriptPath == nil)
            }
        }
    }
}
