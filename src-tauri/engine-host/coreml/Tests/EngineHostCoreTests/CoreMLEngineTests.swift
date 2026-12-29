import CoreML
import Foundation
import Testing
@testable import SagascriptEngineHostCore

private let modelComponents = ["Preprocessor", "Encoder", "Decoder", "JointDecisionv3"]

private func makeTempDir() throws -> URL {
    let dir = FileManager.default.temporaryDirectory
        .appendingPathComponent("coreml-engine-test-\(UUID().uuidString)", isDirectory: true)
    try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    return dir
}

private func writeDummyCompiledModel(named name: String, in directory: URL, contents: Data = Data([0xDE, 0xAD, 0xBE, 0xEF])) throws {
    let modelDir = directory.appendingPathComponent("\(name).mlmodelc", isDirectory: true)
    try FileManager.default.createDirectory(at: modelDir, withIntermediateDirectories: true)
    try contents.write(to: modelDir.appendingPathComponent("coremldata.bin"))
}

private func writeFloatsLE(_ values: [Float], to url: URL) throws {
    var data = Data(capacity: values.count * 4)
    for value in values {
        var bits = value.bitPattern.littleEndian
        withUnsafeBytes(of: &bits) { data.append(contentsOf: $0) }
    }
    try data.write(to: url)
}

private func makeRequest(
    pcmPath: String,
    offsetSamples: Int = 0,
    numSamples: Int = 4,
    sampleRate: Int = 16_000,
    format: String = "f32le",
    priority: WindowPriority = .interactive
) -> WindowRequest {
    WindowRequest(
        pcmPath: pcmPath,
        offsetSamples: offsetSamples,
        numSamples: numSamples,
        sampleRate: sampleRate,
        format: format,
        priority: priority
    )
}

private func expectEngineError(
    _ code: WireErrorCode,
    containing fragment: String? = nil,
    retryable: Bool = false,
    _ body: () throws -> Void
) {
    do {
        try body()
        Issue.record("expected EngineHostError(.\(code))")
    } catch let error as EngineHostError {
        #expect(error.code == code)
        #expect(error.retryable == retryable)
        if let fragment {
            #expect(error.message.contains(fragment), "'\(error.message)' missing '\(fragment)'")
        }
    } catch {
        Issue.record("expected EngineHostError(.\(code)), got \(error)")
    }
}

// MARK: - load preflight & state reset

@Test func loadRejectsMissingModelDirectoryAndLeavesStateClean() throws {
    let root = try makeTempDir(); defer { try? FileManager.default.removeItem(at: root) }
    let engine = CoreMLEngine(cacheDirectory: root.appendingPathComponent("cache"))
    let missing = root.appendingPathComponent("does-not-exist").path

    expectEngineError(.modelMissing, containing: "does not exist") {
        _ = try engine.load(modelDirectory: missing, modelID: "m", computeUnits: "ane")
    }
    #expect(!engine.isLoading)
    #expect(engine.loadedModelID == nil)

    // Dangling symlink resolves to a missing target.
    let link = root.appendingPathComponent("dangling-link")
    try FileManager.default.createSymbolicLink(at: link, withDestinationURL: root.appendingPathComponent("missing-target"))
    expectEngineError(.modelMissing, containing: "does not exist") {
        _ = try engine.load(modelDirectory: link.path, modelID: "m", computeUnits: "ane")
    }
    #expect(!engine.isLoading)
    #expect(engine.loadedModelID == nil)
}

@Test func loadRejectsInvalidComputeUnitsAndValidNamesMapCorrectly() throws {
    let root = try makeTempDir(); defer { try? FileManager.default.removeItem(at: root) }
    let modelDir = root.appendingPathComponent("model", isDirectory: true)
    try FileManager.default.createDirectory(at: modelDir, withIntermediateDirectories: true)
    let engine = CoreMLEngine(cacheDirectory: root.appendingPathComponent("cache"))

    #expect(try engine.makeComputeUnits("ane") == .cpuAndNeuralEngine)
    #expect(try engine.makeComputeUnits("gpu") == .cpuAndGPU)
    #expect(try engine.makeComputeUnits("cpu") == .cpuOnly)
    #expect(try engine.makeComputeUnits("all") == .all)

    for invalid in ["", "ANE", "mps", "tpu", "neural"] {
        expectEngineError(.badRequest, containing: "compute_units must be ane, gpu, cpu, or all") {
            _ = try engine.load(modelDirectory: modelDir.path, modelID: "m", computeUnits: invalid)
        }
        #expect(!engine.isLoading)
        #expect(engine.loadedModelID == nil)
    }
}

@Test func loadReportsEachMissingComponentAndMissingVocabulary() throws {
    let root = try makeTempDir(); defer { try? FileManager.default.removeItem(at: root) }
    let engine = CoreMLEngine(cacheDirectory: root.appendingPathComponent("cache"))

    for missingName in modelComponents {
        let modelDir = root.appendingPathComponent("missing-\(missingName)", isDirectory: true)
        try FileManager.default.createDirectory(at: modelDir, withIntermediateDirectories: true)
        for name in modelComponents where name != missingName {
            try writeDummyCompiledModel(named: name, in: modelDir)
        }
        try Data("{\"0\":\"▁hi\"}".utf8).write(to: modelDir.appendingPathComponent("parakeet_vocab.json"))

        expectEngineError(.modelMissing, containing: "Missing \(missingName).mlmodelc or \(missingName).mlpackage") {
            _ = try engine.load(modelDirectory: modelDir.path, modelID: "m", computeUnits: "cpu")
        }
        #expect(!engine.isLoading)
        #expect(engine.loadedModelID == nil)
    }

    // All components present (mix of .mlmodelc and .mlpackage) but vocabulary absent -> fails before compiling.
    let noVocab = root.appendingPathComponent("no-vocab", isDirectory: true)
    try FileManager.default.createDirectory(at: noVocab, withIntermediateDirectories: true)
    for name in modelComponents where name != "Encoder" {
        try writeDummyCompiledModel(named: name, in: noVocab)
    }
    try FileManager.default.createDirectory(at: noVocab.appendingPathComponent("Encoder.mlpackage"), withIntermediateDirectories: true)

    // Load through a symlink to verify symlink resolution finds the directory and its components.
    let symlink = root.appendingPathComponent("no-vocab-link")
    try FileManager.default.createSymbolicLink(at: symlink, withDestinationURL: noVocab)

    expectEngineError(.modelMissing, containing: "Missing parakeet_vocab.json") {
        _ = try engine.load(modelDirectory: symlink.path, modelID: "m", computeUnits: "cpu")
    }
    #expect(!engine.isLoading)
    #expect(engine.loadedModelID == nil)
}

@Test func loadFailureOnCorruptCompiledModelReportsModelLoadFailedAndResetsLoading() throws {
    let root = try makeTempDir(); defer { try? FileManager.default.removeItem(at: root) }
    let modelDir = root.appendingPathComponent("corrupt-model", isDirectory: true)
    try FileManager.default.createDirectory(at: modelDir, withIntermediateDirectories: true)
    for name in modelComponents {
        try writeDummyCompiledModel(named: name, in: modelDir)
    }
    try Data("{\"0\":\"▁hi\"}".utf8).write(to: modelDir.appendingPathComponent("parakeet_vocab.json"))
    let engine = CoreMLEngine(cacheDirectory: root.appendingPathComponent("cache"))

    expectEngineError(.modelLoadFailed) {
        _ = try engine.load(modelDirectory: modelDir.path, modelID: "corrupt", computeUnits: "cpu")
    }
    #expect(!engine.isLoading)
    #expect(engine.loadedModelID == nil)
    #expect(try engine.canary() == nil)
}

// MARK: - vocabulary schema parsing

@Test func loadVocabularyParsesValidAndNormalizesLeadingSpaces() throws {
    let root = try makeTempDir(); defer { try? FileManager.default.removeItem(at: root) }
    let engine = CoreMLEngine(cacheDirectory: root.appendingPathComponent("cache"))
    let vocabURL = root.appendingPathComponent("parakeet_vocab.json")
    try Data(#"{"0":"<unk>","1":" hej","2":"▁då","3":"en"}"#.utf8).write(to: vocabURL)

    let vocab = try engine.loadVocabulary(at: vocabURL)
    #expect(vocab == [0: "<unk>", 1: "▁hej", 2: "▁då", 3: "en"])
}

@Test func loadVocabularyRejectsInvalidSchemas() throws {
    let root = try makeTempDir(); defer { try? FileManager.default.removeItem(at: root) }
    let engine = CoreMLEngine(cacheDirectory: root.appendingPathComponent("cache"))
    let vocabURL = root.appendingPathComponent("parakeet_vocab.json")

    let invalidCases: [(json: String, fragment: String)] = [
        (#"["a","b"]"#, "not a JSON object"),
        (#"{}"#, "empty"),
        (#"{"abc":"▁hi"}"#, "invalid entry"),
        (#"{"1.5":"▁hi"}"#, "invalid entry"),
        (#"{"99999999999999999999999":"▁hi"}"#, "invalid entry"),
        (#"{"0":42}"#, "invalid entry"),
        (#"{"0":null}"#, "invalid entry"),
        (#"{"0":["▁hi"]}"#, "invalid entry"),
    ]
    for item in invalidCases {
        try Data(item.json.utf8).write(to: vocabURL)
        expectEngineError(.modelLoadFailed, containing: item.fragment) {
            _ = try engine.loadVocabulary(at: vocabURL)
        }
    }

    // Malformed JSON fails parsing (CoreMLEngine.load wraps this into .modelLoadFailed).
    try Data("{not json".utf8).write(to: vocabURL)
    #expect(throws: (any Error).self) {
        _ = try engine.loadVocabulary(at: vocabURL)
    }
}

// MARK: - transcribe preflight, unloaded, and cancellation

@Test func transcribePreflightValidatesRequestBeforeNotLoaded() throws {
    let root = try makeTempDir(); defer { try? FileManager.default.removeItem(at: root) }
    let engine = CoreMLEngine(cacheDirectory: root.appendingPathComponent("cache"))
    let missingPCM = root.appendingPathComponent("nonexistent.pcm").path

    expectEngineError(.badRequest, containing: "sample_rate must be 16000") {
        _ = try engine.transcribe(makeRequest(pcmPath: missingPCM, sampleRate: 8_000), isCancelled: { false })
    }
    expectEngineError(.badRequest, containing: "format must be f32le") {
        _ = try engine.transcribe(makeRequest(pcmPath: missingPCM, format: "s16le"), isCancelled: { false })
    }
    expectEngineError(.badRequest, containing: "offset_samples and num_samples must be valid") {
        _ = try engine.transcribe(makeRequest(pcmPath: missingPCM, offsetSamples: -1, numSamples: 4), isCancelled: { false })
    }
    expectEngineError(.badRequest, containing: "offset_samples and num_samples must be valid") {
        _ = try engine.transcribe(makeRequest(pcmPath: missingPCM, offsetSamples: 0, numSamples: 0), isCancelled: { false })
    }
    expectEngineError(.badRequest, containing: "offset_samples and num_samples must be valid") {
        _ = try engine.transcribe(makeRequest(pcmPath: missingPCM, offsetSamples: 0, numSamples: -4), isCancelled: { false })
    }

    // Valid request with no loaded model reports .notLoaded even if cancelled.
    expectEngineError(.notLoaded, containing: "No CoreML model is loaded") {
        _ = try engine.transcribe(makeRequest(pcmPath: missingPCM), isCancelled: { false })
    }
    expectEngineError(.notLoaded, containing: "No CoreML model is loaded") {
        _ = try engine.transcribe(makeRequest(pcmPath: missingPCM), isCancelled: { true })
    }

    // Canary and unload are safe with no loaded model.
    #expect(try engine.canary() == nil)
    engine.unload()
    #expect(!engine.isLoading)
    #expect(engine.loadedModelID == nil)
}

@Test func checkCancelledThrowsCancelledOnlyWhenTrue() throws {
    let root = try makeTempDir(); defer { try? FileManager.default.removeItem(at: root) }
    let engine = CoreMLEngine(cacheDirectory: root.appendingPathComponent("cache"))

    try engine.checkCancelled { false }
    expectEngineError(.cancelled, containing: "cancelled") {
        try engine.checkCancelled { true }
    }
}

// MARK: - PCM reading

@Test func readSamplesDecodesLittleEndianRangeAndZeroPads() throws {
    let root = try makeTempDir(); defer { try? FileManager.default.removeItem(at: root) }
    let pcmURL = root.appendingPathComponent("audio.pcm")
    let source: [Float] = [1.0, -2.5, 0.0, -0.0, 3.25, -4.75]
    try writeFloatsLE(source, to: pcmURL)

    let engine = CoreMLEngine(cacheDirectory: root.appendingPathComponent("cache"))
    let read = try engine.readSamples(
        request: makeRequest(pcmPath: pcmURL.path, offsetSamples: 2, numSamples: 3),
        paddedTo: 6
    )
    #expect(read.count == 6)
    #expect(read[0].bitPattern == Float(0.0).bitPattern)
    #expect(read[1].bitPattern == Float(-0.0).bitPattern)
    #expect(read[2] == 3.25)
    #expect(read[3] == 0 && read[4] == 0 && read[5] == 0)
}

@Test func readSamplesRejectsOverflowMissingShortReadAndDirectory() throws {
    let root = try makeTempDir(); defer { try? FileManager.default.removeItem(at: root) }
    let engine = CoreMLEngine(cacheDirectory: root.appendingPathComponent("cache"))

    // Integer overflow in byteOffset and byteCount.
    let missingPCM = root.appendingPathComponent("missing.pcm").path
    expectEngineError(.badRequest, containing: "PCM range is too large") {
        _ = try engine.readSamples(request: makeRequest(pcmPath: missingPCM, offsetSamples: Int.max / 4 + 1, numSamples: 1), paddedTo: 1)
    }
    expectEngineError(.badRequest, containing: "PCM range is too large") {
        _ = try engine.readSamples(request: makeRequest(pcmPath: missingPCM, offsetSamples: 0, numSamples: Int.max / 4 + 1), paddedTo: 1)
    }

    // Missing PCM file.
    expectEngineError(.badRequest, containing: "Cannot open pcm_path") {
        _ = try engine.readSamples(request: makeRequest(pcmPath: missingPCM), paddedTo: 4)
    }

    // Short read: truncated mid-sample, offset past EOF, and combined range past Int.max.
    let pcmURL = root.appendingPathComponent("short.pcm")
    try Data([0, 1, 2, 3, 4, 5]).write(to: pcmURL)  // 6 bytes (< 2 float32 samples)
    expectEngineError(.badRequest, containing: "does not contain the requested range") {
        _ = try engine.readSamples(request: makeRequest(pcmPath: pcmURL.path, offsetSamples: 0, numSamples: 2), paddedTo: 2)
    }
    expectEngineError(.badRequest, containing: "does not contain the requested range") {
        _ = try engine.readSamples(request: makeRequest(pcmPath: pcmURL.path, offsetSamples: 2, numSamples: 1), paddedTo: 1)
    }
    expectEngineError(.badRequest, containing: "does not contain the requested range") {
        _ = try engine.readSamples(request: makeRequest(pcmPath: pcmURL.path, offsetSamples: Int.max / 8, numSamples: Int.max / 8 + 1), paddedTo: 1)
    }

    // Empty file.
    let emptyURL = root.appendingPathComponent("empty.pcm")
    try Data().write(to: emptyURL)
    expectEngineError(.badRequest, containing: "does not contain the requested range") {
        _ = try engine.readSamples(request: makeRequest(pcmPath: emptyURL.path, offsetSamples: 0, numSamples: 1), paddedTo: 1)
    }

    // Directory path fails to read as PCM.
    expectEngineError(.badRequest) {
        _ = try engine.readSamples(request: makeRequest(pcmPath: root.path, offsetSamples: 0, numSamples: 1), paddedTo: 1)
    }
}
