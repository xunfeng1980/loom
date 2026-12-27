// This host selects local files and displays receipts. Only the bundled
// runtime parses a package, authorizes a decoder or processes input bytes.
import Foundation

struct Preview: Decodable, Sendable {
    struct Dataset: Decodable, Sendable {
        let reusable: Bool
        let input_bytes: Int64
    }
    let hash: String
    let columns: [String]
    let dataset: Dataset?
    let anonymous_input_access: String?
    let file_binding: Binding?
    struct Binding: Decodable, Sendable {}
}

struct Report: Decodable, Sendable {
    struct Entry: Decodable, Sendable {
        let input: String
        let source_plan_blake3: String?
        let input_blake3: String?
        let status: String
        let output_rows: Int?
        let csv: String?
        let error: String?
    }
    let plan_blake3: String
    let files: [Entry]
    let max_steps_per_file: Int
    func canRetry(_ index: Int) -> Bool {
        files.indices.contains(index) && max_steps_per_file < Runtime.retrySteps &&
            files[index].status == "rejected" &&
            files[index].error?.hasPrefix("resource_limit/step_budget:") == true
    }
    let succeeded: Int
    let failed: Int
}

struct Failure: LocalizedError {
    let message: String
    init(_ message: String) { self.message = message }
    var errorDescription: String? { message }
}

struct Runtime: Sendable {
    // Granted only after a new, explicit decision on a single failed file.
    static let retrySteps = 33_554_432
    let executable: URL

    private func call(_ arguments: [String]) throws -> (Int32, Data) {
        let process = Process()
        let pipe = Pipe()
        process.executableURL = executable
        process.arguments = arguments
        process.environment = ["PATH": ""]
        process.standardOutput = pipe
        process.standardError = pipe
        try process.run()
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        return (process.terminationStatus, data)
    }

    private func failure(_ bytes: Data) -> Failure {
        let text = String(decoding: bytes.prefix(2048), as: UTF8.self)
            .trimmingCharacters(in: .whitespacesAndNewlines)
        return Failure(text.isEmpty ? "读取程序没有返回完整结果。" : text)
    }

    func inspect(_ url: URL) async throws -> Preview {
        try await Task.detached {
            let (status, data) = try call(["inspect", url.path])
            guard status == 0 else { throw failure(data) }
            let preview = try JSONDecoder().decode(Preview.self, from: data)
            guard ["buffered", "sequential"].contains(preview.anonymous_input_access),
                preview.dataset != nil || preview.file_binding == nil else {
                throw Failure("请选择包含原件的 .loom.tar 文件，或可复用的 .substrait 读法。")
            }
            return preview
        }.value
    }

    // Use a separate mode for archives. A mixed list must never be read as raw bytes.
    static func usesArchivedData(_ plan: URL, inputs: [URL]) throws -> Bool {
        let packages = inputs.filter { $0.path.hasSuffix(".loom.tar") }
        guard !packages.isEmpty else { return false }
        guard packages.count == inputs.count, plan.pathExtension == "substrait" else {
            throw Failure("复查旧数据包时，请单独选择一份 .substrait 读法和一个或多个 .loom.tar 包。原始文件请另选一批。")
        }
        return true
    }

    func export(_ url: URL, expected: String, inputs: [URL], to directory: URL,
                retry: Bool = false) async throws -> Report {
        try await Task.detached {
            var arguments = ["export", url.path, "--expect-plan", expected, "-o", directory.path]
            if retry {
                guard inputs.count <= 1 else { throw Failure("一次只能重试一份原件。") }
                arguments += ["--max-steps", String(Self.retrySteps)]
            }
            let review = try Self.usesArchivedData(url, inputs: inputs)
            if !inputs.isEmpty {
                arguments += [review ? "--data-from" : "--input"] + inputs.map(\.path)
            }
            guard !FileManager.default.fileExists(atPath: directory.path) else {
                throw Failure("这个结果目录已经存在。请选择新目录。")
            }
            let (status, data) = try call(arguments)
            // A mixed batch intentionally exits nonzero. Show the failed files
            // alongside successful ones, never a stale or unrelated receipt.
            let target = directory.appendingPathComponent("report.json")
            guard let result = try? JSONDecoder().decode(Report.self, from: Data(contentsOf: target)),
                result.plan_blake3 == expected,
                !retry || result.max_steps_per_file == Self.retrySteps,
                result.files.map(\.input) == (inputs.isEmpty ? [url.path] : inputs.map(\.path)),
                result.succeeded + result.failed == result.files.count,
                result.files.filter({ $0.error == nil }).allSatisfy({
                    $0.input_blake3 != nil && ($0.source_plan_blake3 != nil) == review
                }),
                status == (result.failed == 0 ? 0 : 1)
            else { throw failure(data) }
            return result
        }.value
    }
}
