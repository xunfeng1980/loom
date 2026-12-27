import AppKit
import QuickLook
import SwiftUI
import TabularData
import UniformTypeIdentifiers

@main
struct LoomReader: App {
    @StateObject private var model = ReaderModel()

    var body: some Scene {
        Window("Loom Reader", id: "reader") {
            ReaderView(model: model)
        }
        .defaultSize(width: 840, height: 520)
        .windowResizability(.contentMinSize)
        .commands {
            CommandGroup(replacing: .newItem) {
                Button("选择数据包或读法…") { model.choosePlan() }
                    .keyboardShortcut("o")
                    .disabled(model.busy)
            }
        }
    }
}

@MainActor
final class ReaderModel: ObservableObject {
    struct Selection {
        let url: URL
        let preview: Preview
    }
    @Published var selection: Selection?
    @Published var inputs: [URL] = []
    @Published var busy = false
    @Published var error: String?
    @Published var result: Report?
    @Published var output: URL?
    @Published var changed = false

    let runtime = Runtime(executable: Bundle.main.bundleURL
        .appendingPathComponent("Contents/Helpers/loom-runtime"))
    let sample = Bundle.main.url(forResource: "sintef.loom", withExtension: "tar")
    let reviewExample = Bundle.main.url(forResource: "review-3.8", withExtension: "substrait")
    var reviewing: Bool { inputs.first?.path.hasSuffix(".loom.tar") == true }

    var targets: [URL] {
        if inputs.isEmpty, let selection, selection.preview.dataset != nil {
            return [selection.url]
        }
        return inputs
    }

    func choosePlan() {
        let panel = NSOpenPanel()
        panel.title = "选择数据包或读法"
        panel.allowedContentTypes = ["tar", "substrait"].compactMap { UTType(filenameExtension: $0) }
        guard panel.runModal() == .OK, let url = panel.url else { return }
        load(url)
    }

    func chooseReview() {
        guard let selection, selection.preview.dataset != nil, inputs.isEmpty else { return }
        let panel = NSOpenPanel()
        panel.title = "为这份原件选择新的读法"
        panel.allowedContentTypes = [UTType(filenameExtension: "substrait")].compactMap { $0 }
        guard panel.runModal() == .OK, let rule = panel.url else { return }
        load(rule, files: [selection.url])
    }

    func load(_ url: URL, files: [URL] = []) {
        guard !busy else { return }
        guard url.path.hasSuffix(".loom.tar") || url.pathExtension == "substrait" else {
            error = "请先打开 .loom.tar 数据包或 .substrait 文件。"
            return
        }
        busy = true
        Task {
            defer { busy = false }
            do {
                _ = try Runtime.usesArchivedData(url, inputs: files)
                let preview = try await runtime.inspect(url)
                if !files.isEmpty && preview.dataset?.reusable == false {
                    throw Failure("这份读法只适用于包内原件。")
                }
                changed = selection.map { $0.preview.hash != preview.hash } ?? false
                selection = Selection(url: url, preview: preview)
                replaceInputs(files)
            } catch { self.error = "无法打开这份读法，请确认文件完整且版本受支持。\n\n" + error.localizedDescription }
        }
    }

    func replaceInputs(_ files: [URL]) {
        if let selection {
            do { _ = try Runtime.usesArchivedData(selection.url, inputs: files) }
            catch { self.error = error.localizedDescription; return }
        }
        inputs = files
        output = nil
        result = nil
        error = nil
    }

    func chooseInputs() {
        let panel = NSOpenPanel()
        panel.title = selection?.preview.dataset == nil ? "选择原件，或选择一批旧数据包" : "选择一份或多份原件"
        panel.allowsMultipleSelection = true
        if panel.runModal() == .OK { replaceInputs(panel.urls) }
    }

    func drop(_ urls: [URL]) -> Bool {
        guard !busy, !urls.isEmpty, urls.allSatisfy(\.isFileURL) else { return false }
        let rules = urls.filter { $0.pathExtension == "substrait" }
        let packages = urls.filter { $0.path.hasSuffix(".loom.tar") }
        if rules.count == 1, let rule = rules.first {
            var files = urls.filter { $0 != rule }
            if files.isEmpty, let current = selection, current.preview.dataset != nil, inputs.isEmpty {
                files = [current.url]
            }
            load(rule, files: files)
        } else if rules.isEmpty, let selection, selection.preview.dataset == nil {
            replaceInputs(urls)
        } else if rules.isEmpty, packages.count == 1, let package = packages.first {
            load(package, files: urls.filter { $0 != package })
        } else if rules.isEmpty, packages.isEmpty, selection?.preview.dataset?.reusable == true {
            replaceInputs(urls)
        } else {
            error = "每次请选择一份读法，可附带多份原件。"
        }
        return true
    }

    func export(retrying index: Int? = nil) {
        guard !busy, selection != nil, !targets.isEmpty else { return }
        let panel = NSOpenPanel()
        panel.title = "选择存放结果的位置"
        if let index {
            guard targets.indices.contains(index), result?.canRetry(index) == true else { return }
            panel.message = "只重试「\(targets[index].lastPathComponent)」。本次允许最多 33,554,432 步，可能需要更多时间。将结果另存到新目录，保留原批次。"
            panel.prompt = "允许并重试"
        } else {
            panel.message = "将新建一个目录，每份成功的原件对应一个 CSV，另附一份检查记录。"
            panel.prompt = "导出到这里"
        }
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.canCreateDirectories = true
        guard panel.runModal() == .OK, let parent = panel.url else { return }
        let directory = parent.appendingPathComponent("Loom-" + UUID().uuidString.prefix(8))
        Task { await performExport(to: directory, retrying: index) }
    }

    func performExport(to directory: URL, retrying index: Int? = nil) async {
        guard !busy, let selection, !targets.isEmpty else { return }
        let chosen: [URL]
        if let index {
            guard targets.indices.contains(index), result?.canRetry(index) == true,
                  result?.files[index].input == targets[index].path else { return }
            chosen = inputs.isEmpty ? [] : [inputs[index]]
        } else {
            chosen = inputs
        }
        busy = true
        defer { busy = false }
        result = nil
        output = nil
        error = nil
        do {
            let report = try await runtime.export(selection.url, expected: selection.preview.hash,
                                                  inputs: chosen, to: directory, retry: index != nil)
            inputs = chosen
            result = report
            output = directory
        } catch {
            let detail = error.localizedDescription
            self.error = detail.contains("plan_mismatch")
                ? "选择后，读法文件已更改。请重新选择并核对读法指纹。"
                : detail
        }
    }
}

struct ReaderView: View {
    @ObservedObject var model: ReaderModel
    @State private var targeted = false
    @State private var previewCSV: URL?

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            if let plan = model.selection { workspace(plan) } else { welcome }
            footer
        }
        .padding(26)
        .frame(minWidth: 700, maxWidth: .infinity, minHeight: 475, maxHeight: .infinity)
        .background(Color(nsColor: .windowBackgroundColor))
        .overlay(RoundedRectangle(cornerRadius: 12)
            .stroke(targeted ? Color.accentColor : .clear, lineWidth: 3).padding(4))
        .dropDestination(for: URL.self) { urls, _ in model.drop(urls) }
            isTargeted: { targeted = $0 }
        .disabled(model.busy)
        .quickLookPreview($previewCSV)
        .alert("暂时无法继续", isPresented: Binding(
            get: { model.error != nil }, set: { if !$0 { model.error = nil } }
        )) {
            Button("知道了", role: .cancel) {}
        } message: { Text(model.error ?? "") }
    }

    private var welcome: some View {
        VStack(spacing: 15) {
            Spacer()
            Image(nsImage: NSApp.applicationIconImage)
                .resizable().frame(width: 82, height: 82)
            Text("把原始记录读成表").font(.system(size: 26, weight: .semibold))
            Text("拖入一个数据包，或选择读法来处理自己的文件。")
                .font(.body).foregroundStyle(.secondary)
            HStack(spacing: 12) {
                Button("选择文件…") { model.choosePlan() }
                    .keyboardShortcut(.defaultAction)
                if let sample = model.sample {
                    Button("试用新威电池样例") { model.load(sample) }
                }
            }.controlSize(.large).padding(.top, 8)
            Text(".loom.tar   ·   .substrait")
                .font(.system(.caption, design: .monospaced)).foregroundStyle(.secondary)
            Spacer()
        }
        .frame(maxWidth: .infinity)
        .background(.background, in: RoundedRectangle(cornerRadius: 12))
    }

    @ViewBuilder private func workspace(_ plan: ReaderModel.Selection) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Button {
                    model.replaceInputs([])
                    model.selection = nil
                } label: { Image(systemName: "chevron.left") }
                    .help("返回首页").accessibilityLabel("返回首页")
                Text(plan.url.lastPathComponent).font(.title2.bold())
                    .lineLimit(1).truncationMode(.middle)
                Spacer()
                Button("更换读法…") { model.choosePlan() }
            }
            HStack {
                Text(plan.preview.dataset?.reusable == false ? "仅限包内原件" : "可用于下一批")
                if let size = plan.preview.dataset?.input_bytes {
                    Text("·  原件 " + ByteCountFormatter.string(fromByteCount: size, countStyle: .file))
                }
                Text("·  读法 " + plan.preview.hash.prefix(12))
                    .monospacedDigit().textSelection(.enabled).help(plan.preview.hash)
                if model.changed {
                    Label("读法已更换", systemImage: "arrow.triangle.2.circlepath").foregroundStyle(.orange)
                }
            }.font(.callout).foregroundStyle(.secondary)
            let columns = plan.preview.columns.joined(separator: " · ")
            Text(columns).font(.system(size: 11, design: .monospaced))
                .lineLimit(2).textSelection(.enabled).help(columns)
        }
        Divider()
        HStack {
            let embedded = model.inputs.isEmpty && plan.preview.dataset != nil
            Text(embedded || model.reviewing ? "包内原件" : "本地原件").font(.headline)
            Text("\(model.targets.count) 份").foregroundStyle(.secondary)
            Spacer()
            if embedded {
                if let rule = model.reviewExample, plan.url == model.sample {
                    Button("试查 3.8 V 附近") { model.load(rule, files: [plan.url]) }
                        .help("找出略高于 3.8 V、保留四位小数后可能显示为 3.8000 V 的记录。")
                }
                Button("用新读法复查…") { model.chooseReview() }
            } else if model.reviewing {
                Text("仅执行上方读法").foregroundStyle(.secondary)
            } else if !model.inputs.isEmpty && plan.preview.dataset != nil {
                Button("使用包内原件") { model.replaceInputs([]) }
            }
            if plan.preview.dataset?.reusable != false {
                Button(model.inputs.isEmpty ? (embedded ? "选择本地原件…" : "选择原件或旧包…") : "重新选择…") {
                    model.chooseInputs()
                }
            }
        }
        ScrollView {
            LazyVStack(spacing: 0) {
                if model.targets.isEmpty {
                    Text("把一份或多份原件拖到这里").foregroundStyle(.secondary).padding(44)
                }
                ForEach(Array(model.targets.enumerated()), id: \.offset) { index, url in
                    if index != 0 { Divider() }
                    let entry = model.result.flatMap { $0.files.indices.contains(index) ? $0.files[index] : nil }
                    fileRow(url, index: index, entry)
                    if model.targets.count == 1, let dir = model.output,
                       entry?.csv == "0001.csv", let count = entry?.output_rows, count > 0 {
                        FirstRows(file: dir.appendingPathComponent("0001.csv"),
                                  columns: plan.preview.columns, count: min(5, count))
                            .id(dir)
                    }
                }
            }.frame(maxWidth: .infinity)
        }
        .frame(maxHeight: .infinity)
        .background(.background, in: RoundedRectangle(cornerRadius: 9))
    }

    private func fileRow(_ url: URL, index: Int, _ entry: Report.Entry?) -> some View {
        HStack(alignment: .firstTextBaseline) {
            if let entry {
                Image(systemName: entry.error == nil ? "checkmark.circle.fill" : "exclamationmark.triangle.fill")
                    .foregroundStyle(entry.error == nil ? Color.green : Color.orange)
            } else { Image(systemName: "doc").foregroundStyle(.secondary) }
            VStack(alignment: .leading, spacing: 4) {
                Text(model.inputs.isEmpty ? "随数据包附带的原件" : url.lastPathComponent)
                    .lineLimit(1).truncationMode(.middle).help(url.path)
                if let original = entry?.source_plan_blake3 {
                    Text("包内读法 " + original.prefix(12) + " · 未执行")
                        .font(.caption).foregroundStyle(.secondary).help(original)
                }
                if let error = entry?.error {
                    Text(explanation(error)).font(.callout).textSelection(.enabled)
                        .foregroundStyle(.secondary).help(error)
                }
            }
            Spacer()
            if let rows = entry?.output_rows, let name = entry?.csv {
                Text(rows == 0 ? "已检查，零行" : "\(rows) 行").monospacedDigit()
                if let output = model.output, name == String(format: "%04d.csv", index + 1) {
                    Button("预览 " + name) { previewCSV = output.appendingPathComponent(name) }
                }
            } else if model.result?.canRetry(index) == true {
                Button("提高上限重试…") { model.export(retrying: index) }
                    .help("只重试这一份。确认后最多允许 33,554,432 步。")
            } else if entry != nil {
                Text("未导出").foregroundStyle(.orange)
            } else { Text("待检查").foregroundStyle(.secondary) }
        }.padding(13)
    }

    private func explanation(_ detail: String) -> String {
        if detail.contains("No such file") { return "找不到这份文件，请确认原件是否被移动。" }
        if detail.contains("Permission denied") || detail.contains("Operation not permitted") {
            return "没有读取权限，请检查文件的访问设置。"
        }
        if detail.contains("field file_version") || detail.contains("field layout_version") {
            return "文件版本与读法不匹配，请换用对应版本的读法。"
        }
        if detail.hasPrefix("resource_limit/step_budget:") {
            return "计算步数达到上限，本次未导出。"
        }
        if detail.contains("record row budget") {
            return "原件记录数超出上限，增加计算步数也无法处理。"
        }
        if detail.contains("budget") { return "输入或结果超过本次运行的资源限制。" }
        if detail.contains("truncated") || detail.contains("incomplete") { return "文件内容不完整，请检查原件。" }
        if detail.contains("validation failed") { return "原件未通过检查。将鼠标停在此处查看未通过的字段。" }
        return detail
    }

    private var footer: some View {
        HStack {
            if model.busy {
                ProgressView().controlSize(.small)
                Text("正在本机处理…")
            } else if let result = model.result, let dir = model.output {
                Text("已导出 \(result.succeeded) 份，失败 \(result.failed) 份").font(.headline)
                Spacer()
                Button(result.max_steps_per_file == Runtime.retrySteps ? "用默认上限导出…" : "重新导出…") {
                    model.export()
                }
                Button("查看结果目录") { NSWorkspace.shared.open(dir) }
                    .controlSize(.large).keyboardShortcut(.defaultAction)
            } else {
                Label("仅在本机处理，原件保持不变", systemImage: "lock")
                    .font(.callout).foregroundStyle(.secondary)
                Spacer()
                if model.selection != nil {
                    Button("导出 CSV…") { model.export() }.controlSize(.large)
                        .keyboardShortcut(.defaultAction).disabled(model.targets.isEmpty)
                }
            }
        }.frame(height: 32)
    }
}

// Read only a few rows from the completed CSV for display. Keep all fields
// as text. The preview never substitutes for the runtime or writes results.
private struct FirstRows: View {
    let file: URL
    let columns: [String]
    let count: Int
    @State private var rows: [[String]] = []

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if !rows.isEmpty {
                Text("前 \(rows.count) 行").font(.caption).foregroundStyle(.secondary)
                ScrollView(.horizontal) {
                    Grid(alignment: .leading, horizontalSpacing: 13, verticalSpacing: 9) {
                        GridRow {
                            ForEach(columns.indices, id: \.self) { Text(columns[$0]).bold() }
                        }.foregroundStyle(.secondary)
                        ForEach(rows.indices, id: \.self) { index in
                            GridRow {
                                ForEach(rows[index].indices, id: \.self) { Text(rows[index][$0]) }
                            }
                        }
                    }
                    .font(.system(size: 11, design: .monospaced))
                    .textSelection(.enabled)
                    .padding(.vertical, 5)
                }
            }
        }
        .padding(.horizontal, 14)
        .task {
            rows = await Task.detached { [file, count, columns] in
                let types = Dictionary(columns.map { ($0, CSVType.string) }, uniquingKeysWith: { a, _ in a })
                guard let data = try? DataFrame(contentsOfCSVFile: file, rows: 0..<count, types: types,
                                                options: CSVReadingOptions(nilEncodings: [])),
                      data.columns.map(\.name) == columns else { return [[String]]() }
                return data.rows.map { row in
                    columns.map {
                        let text = (row[$0] as? String) ?? ""
                        return text.count > 100 ? String(text.prefix(99)) + "…" : text
                    }
                }
            }.value
        }
    }
}
