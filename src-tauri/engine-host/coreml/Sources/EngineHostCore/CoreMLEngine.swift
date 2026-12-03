// Portions of the TDT greedy-decoding structure are adapted from FluidAudio
// v0.17.4 (Apache-2.0); see NOTICE for attribution.
@preconcurrency import CoreML
import Foundation

public final class CoreMLEngine: EngineBackend {
    private final class LoadedModel {
        let boostTries = BoostTrieCache()
        let preprocessor: MLModel
        let encoder: MLModel
        let decoder: MLModel
        let joint: MLModel
        let vocabulary: [Int: String]
        let modelID: String
        let windowSamples: Int
        let windowSeconds: Double
        let frameSeconds: Double
        let encoderFrames: Int
        let encoderHidden: Int
        let decoderLayers: Int
        let decoderHidden: Int
        let blankID: Int
        let encoderMelPrecision: TensorPrecision
        /// What the encoder was loaded with: only an encoder that may run on the Neural Engine can
        /// have an evicted ANE program to recompile (`canary`).
        let encoderComputeUnits: MLComputeUnits

        init(
            preprocessor: MLModel,
            encoder: MLModel,
            decoder: MLModel,
            joint: MLModel,
            vocabulary: [Int: String],
            modelID: String,
            windowSamples: Int,
            windowSeconds: Double,
            frameSeconds: Double,
            encoderFrames: Int,
            encoderHidden: Int,
            decoderLayers: Int,
            decoderHidden: Int,
            blankID: Int,
            encoderMelPrecision: TensorPrecision,
            encoderComputeUnits: MLComputeUnits
        ) {
            self.preprocessor = preprocessor
            self.encoder = encoder
            self.decoder = decoder
            self.joint = joint
            self.vocabulary = vocabulary
            self.modelID = modelID
            self.windowSamples = windowSamples
            self.windowSeconds = windowSeconds
            self.frameSeconds = frameSeconds
            self.encoderFrames = encoderFrames
            self.encoderHidden = encoderHidden
            self.decoderLayers = decoderLayers
            self.decoderHidden = decoderHidden
            self.blankID = blankID
            self.encoderMelPrecision = encoderMelPrecision
            self.encoderComputeUnits = encoderComputeUnits
        }
    }

    private let lock = NSLock()
    private let cacheDirectory: URL
    private var model: LoadedModel?
    private var loading = false
    private var currentCapabilities: HostCapabilities

    public init(cacheDirectory: URL? = nil) {
        if let cacheDirectory {
            self.cacheDirectory = cacheDirectory
        } else {
            let home = FileManager.default.homeDirectoryForCurrentUser
            self.cacheDirectory = home
                .appendingPathComponent("Library/Caches/Sagascript/EngineHost", isDirectory: true)
        }
        self.currentCapabilities = Self.defaultCapabilities
    }

    public var capabilities: HostCapabilities {
        lock.lock(); defer { lock.unlock() }
        return currentCapabilities
    }

    public var loadedModelID: String? {
        lock.lock(); defer { lock.unlock() }
        return model?.modelID
    }

    public var isLoading: Bool {
        lock.lock(); defer { lock.unlock() }
        return loading
    }

    public func load(modelDirectory: String, modelID: String, computeUnits: String) throws -> LoadResult {
        let started = Date()
        // Resolve symlinks once: FileManager enumerators do not descend into a symlinked
        // directory, so a symlinked model dir (or component) would look empty.
        let sourceURL = URL(fileURLWithPath: modelDirectory, isDirectory: true).resolvingSymlinksInPath()
        guard FileManager.default.fileExists(atPath: sourceURL.path) else {
            throw EngineHostError(code: .modelMissing, message: "Model directory does not exist: \(modelDirectory)")
        }
        let units = try makeComputeUnits(computeUnits)

        lock.lock()
        loading = true
        let alreadyLoaded = model?.modelID == modelID && modelDirectory == loadedSourcePath
        lock.unlock()
        defer {
            lock.lock(); loading = false; lock.unlock()
        }

        if alreadyLoaded, let existing = snapshotModel() {
            return LoadResult(
                modelID: existing.modelID,
                loadMilliseconds: 0,
                compiled: false,
                windowSeconds: existing.windowSeconds,
                frameSeconds: existing.frameSeconds,
                vocabularySize: existing.vocabulary.count,
                blankID: existing.blankID
            )
        }

        let prepared = try prepareComponents(
            sourceURL: sourceURL,
            modelID: modelID
        )
        let configuration = MLModelConfiguration()
        configuration.computeUnits = units
        // The mel front end has ops that only run on the CPU; requesting the
        // Neural Engine for it only adds dispatch overhead. The per-token
        // decoder/joint networks are tiny, so the same applies to them when
        // measured (see docs/engine-host-protocol.md tuning notes).
        let preprocessorConfiguration = MLModelConfiguration()
        preprocessorConfiguration.computeUnits = try tuningUnits("SAGASCRIPT_ENGINE_PREPROCESSOR_UNITS", default: .cpuOnly)
        let decoderConfiguration = MLModelConfiguration()
        decoderConfiguration.computeUnits = try tuningUnits("SAGASCRIPT_ENGINE_DECODER_UNITS", default: units)

        do {
            let preprocessor = try MLModel(contentsOf: prepared["Preprocessor"]!, configuration: preprocessorConfiguration)
            let encoder = try MLModel(contentsOf: prepared["Encoder"]!, configuration: configuration)
            let decoder = try MLModel(contentsOf: prepared["Decoder"]!, configuration: decoderConfiguration)
            let joint = try MLModel(contentsOf: prepared["JointDecisionv3"]!, configuration: decoderConfiguration)
            let vocabulary = try loadVocabulary(at: prepared.vocabularyURL)
            let loaded = try makeLoadedModel(
                preprocessor: preprocessor,
                encoder: encoder,
                decoder: decoder,
                joint: joint,
                vocabulary: vocabulary,
                modelID: modelID,
                encoderComputeUnits: units
            )
            lock.lock()
            model = loaded
            loadedSourcePath = modelDirectory
            let overlap = Self.overlapOverride(
                environment: ProcessInfo.processInfo.environment, window: loaded.windowSeconds
            ) ?? (loaded.windowSeconds <= 15 ? 2 : 6)
            currentCapabilities = HostCapabilities(
                maxWindowSeconds: loaded.windowSeconds,
                preferredWindowSeconds: loaded.windowSeconds,
                preferredOverlapSeconds: overlap,
                maxInFlight: configuredMaxInFlight
            )
            lock.unlock()

            return LoadResult(
                modelID: modelID,
                loadMilliseconds: Date().timeIntervalSince(started) * 1000,
                compiled: prepared.compiled,
                windowSeconds: loaded.windowSeconds,
                frameSeconds: loaded.frameSeconds,
                vocabularySize: loaded.vocabulary.count,
                blankID: loaded.blankID
            )
        } catch let error as EngineHostError {
            throw error
        } catch {
            throw EngineHostError(code: .modelLoadFailed, message: error.localizedDescription)
        }
    }

    public func transcribe(_ request: WindowRequest, isCancelled: @escaping () -> Bool) throws -> WindowResult {
        guard request.sampleRate == 16_000 else {
            throw EngineHostError(code: .badRequest, message: "sample_rate must be 16000")
        }
        guard request.format == "f32le" else {
            throw EngineHostError(code: .badRequest, message: "format must be f32le")
        }
        guard request.offsetSamples >= 0, request.numSamples > 0 else {
            throw EngineHostError(code: .badRequest, message: "offset_samples and num_samples must be valid")
        }
        guard let loaded = snapshotModel() else {
            throw EngineHostError(code: .notLoaded, message: "No CoreML model is loaded")
        }
        guard request.numSamples <= loaded.windowSamples else {
            throw EngineHostError(code: .badRequest, message: "num_samples exceeds the loaded model window")
        }
        try checkCancelled(isCancelled)

        StageTrace.emit("work_start", window: request.offsetSamples)
        let samples = try readSamples(request: request, paddedTo: loaded.windowSamples)
        let inference = try infer(
            samples: samples,
            numSamples: request.numSamples,
            loaded: loaded,
            traceWindow: request.offsetSamples,
            boost: request.boost,
            isCancelled: isCancelled
        )
        let decoded = inference.decoded
        return WindowResult(
            tokens: decoded.tokens,
            audioSeconds: Double(request.numSamples) / Double(request.sampleRate),
            preprocessMilliseconds: inference.preprocessMilliseconds,
            encodeMilliseconds: inference.encodeMilliseconds,
            decodeMilliseconds: inference.decodeMilliseconds,
            boostActive: decoded.boostActive,
            boostReason: decoded.boostReason,
            boostMicroseconds: decoded.boostMicroseconds
        )
    }

    /// One encoder frame (1280 samples): the shortest input the pipeline accepts.
    static let canarySamples = 1280

    /// An encoder stage this slow on a Neural Engine encoder is a recompile of an evicted program;
    /// a resident encoder takes 30-40 ms for the canary (docs/engine-host-protocol.md, `warm`).
    static let recompileThresholdMilliseconds = 1000.0

    public func canary() throws -> CanaryResult? {
        guard let loaded = snapshotModel() else { return nil }
        let started = Date()
        // Exactly the production path (`infer`), on silence padded to the model window.
        let inference = try infer(
            samples: [Float](repeating: 0, count: loaded.windowSamples),
            numSamples: min(Self.canarySamples, loaded.windowSamples),
            loaded: loaded,
            boost: nil,
            isCancelled: { false }
        )
        return CanaryResult(
            milliseconds: Date().timeIntervalSince(started) * 1000,
            probableRecompile: Self.isProbableRecompile(
                encodeMilliseconds: inference.encodeMilliseconds,
                encoderComputeUnits: loaded.encoderComputeUnits
            )
        )
    }

    static func isProbableRecompile(encodeMilliseconds: Double, encoderComputeUnits: MLComputeUnits) -> Bool {
        encodeMilliseconds >= recompileThresholdMilliseconds && usesNeuralEngine(encoderComputeUnits)
    }

    static func usesNeuralEngine(_ units: MLComputeUnits) -> Bool {
        units == .cpuAndNeuralEngine || units == .all
    }

    private struct Inference {
        let preprocessMilliseconds: Double
        let encodeMilliseconds: Double
        let decodeMilliseconds: Double
        let decoded: (tokens: [TranscriptionToken], boostActive: Bool?, boostReason: String?, boostMicroseconds: Int)
    }

    /// Everything after the PCM samples are in memory: preprocessor, encoder and TDT decoding.
    /// `transcribe` and `canary` both run it, so the canary exercises the production path.
    private func infer(
        samples: [Float],
        numSamples: Int,
        loaded: LoadedModel,
        traceWindow: Int = -1,
        boost: BoostConfig?,
        isCancelled: @escaping () -> Bool
    ) throws -> Inference {
        try checkCancelled(isCancelled)

        let preprocessStart = Date()
        StageTrace.emit("pre_start", window: traceWindow)
        let audioSignal = try makeFloatArray(samples)
        // The reference pipeline rounds the declared length up to a whole
        // encoder frame (1280 samples), which reproduces its text exactly on the
        // ten fleurs clips but costs one word (Aristoteles -> Aristotels) versus
        // declaring the true length, so the true length is kept.
        let audioLength = try makeIntArray([numSamples])
        let preprocessorInput = try MLDictionaryFeatureProvider(dictionary: [
            "audio_signal": MLFeatureValue(multiArray: audioSignal),
            "audio_length": MLFeatureValue(multiArray: audioLength),
        ])
        let preprocessed = try loaded.preprocessor.prediction(from: preprocessorInput)
        guard let mel = preprocessed.featureValue(for: "mel")?.multiArrayValue else {
            throw EngineHostError(
                code: .engine,
                message: "Preprocessor output 'mel' is missing (outputs: \(preprocessed.featureNames.sorted()))"
            )
        }
        let melLength = intValue(preprocessed, name: "mel_length", fallback: mel.shape.last?.intValue ?? 0)
        let preprocessMilliseconds = Date().timeIntervalSince(preprocessStart) * 1000
        try checkCancelled(isCancelled)

        let encodeStart = Date()
        StageTrace.emit("enc_start", window: traceWindow)
        let melInput = try converted(mel, to: loaded.encoderMelPrecision, feature: "Encoder input 'mel'")
        let encoderLengthInput = try makeIntArray([melLength])
        let encoderInput = try MLDictionaryFeatureProvider(dictionary: [
            "mel": MLFeatureValue(multiArray: melInput),
            "mel_length": MLFeatureValue(multiArray: encoderLengthInput),
        ])
        StageTrace.emit("enc_predict_start", window: traceWindow)
        let encoded = try loaded.encoder.prediction(from: encoderInput)
        StageTrace.emit("enc_predict_end", window: traceWindow)
        guard let encoderOutput = encoded.featureValue(for: "encoder")?.multiArrayValue else {
            throw EngineHostError(
                code: .engine,
                message: "Encoder output 'encoder' is missing (outputs: \(encoded.featureNames.sorted()))"
            )
        }
        let sequenceLength = min(
            intValue(encoded, name: "encoder_length", fallback: loaded.encoderFrames),
            loaded.encoderFrames
        )
        let encodeMilliseconds = Date().timeIntervalSince(encodeStart) * 1000
        try checkCancelled(isCancelled)

        let decodeStart = Date()
        StageTrace.emit("dec_start", window: traceWindow)
        let realAudioSeconds = Double(numSamples) / 16_000
        let decoded = try decode(
            encoderOutput: encoderOutput,
            sequenceLength: sequenceLength,
            loaded: loaded,
            realAudioSeconds: realAudioSeconds,
            boost: boost,
            traceWindow: traceWindow,
            isCancelled: isCancelled
        )
        StageTrace.emit("dec_end", window: traceWindow)
        let decodeMilliseconds = Date().timeIntervalSince(decodeStart) * 1000

        return Inference(
            preprocessMilliseconds: preprocessMilliseconds,
            encodeMilliseconds: encodeMilliseconds,
            decodeMilliseconds: decodeMilliseconds,
            decoded: decoded
        )
    }

    public func unload() {
        lock.lock()
        model = nil
        loadedSourcePath = nil
        currentCapabilities = Self.defaultCapabilities
        lock.unlock()
    }

    private var loadedSourcePath: String?

    private func snapshotModel() -> LoadedModel? {
        lock.lock(); defer { lock.unlock() }
        return model
    }

    private var configuredMaxInFlight: Int { Self.configuredMaxInFlight }

    /// Host scheduler slots. Measured on the 15-minute Swedish benchmark: 1 -> 5.3 s,
    /// 2 -> 3.2 s, 3 -> 2.9 s, 4 -> 2.8 s, 6 -> 2.8 s. The Neural Engine encoder
    /// becomes the bottleneck at 3 batch windows, so batch work needs 3. The client
    /// keeps one slot reserved for interactive dictation (it caps batch windows at
    /// `max_in_flight - 1`), hence 4 slots. `SAGASCRIPT_ENGINE_MAX_IN_FLIGHT`
    /// overrides it for benchmarking.
    static func configuredMaxInFlight(environment: [String: String]) -> Int {
        environment["SAGASCRIPT_ENGINE_MAX_IN_FLIGHT"]
            .flatMap(Int.init).map { max(1, min(8, $0)) } ?? 4
    }

    private static var configuredMaxInFlight: Int {
        configuredMaxInFlight(environment: ProcessInfo.processInfo.environment)
    }

    /// `SAGASCRIPT_ENGINE_OVERLAP_S` (seconds of window overlap, for benchmarking), if set
    /// to a usable number: finite and not negative.
    static func overlapOverride(environment: [String: String]) -> Double? {
        environment["SAGASCRIPT_ENGINE_OVERLAP_S"]
            .flatMap(Double.init).flatMap { $0.isFinite && $0 >= 0 ? $0 : nil }
    }

    /// The override, if it is a valid overlap for windows of `window` seconds: strictly
    /// below the window. The client rejects a host that announces an overlap that is not,
    /// so a larger value is ignored (with a one-line warning to `warn`) instead of
    /// stopping the host.
    static func overlapOverride(
        environment: [String: String],
        window: Double,
        warn: (String) -> Void = { message in
            FileHandle.standardError.write(Data("sagascript-engine-host: \(message)\n".utf8))
        }
    ) -> Double? {
        guard let value = overlapOverride(environment: environment) else { return nil }
        guard value < window else {
            warn("ignoring SAGASCRIPT_ENGINE_OVERLAP_S=\(value): the overlap must be below the \(window) s window")
            return nil
        }
        return value
    }

    /// What `hello` announces, before any model is loaded. The client plans its windows
    /// from these values (only the window length is taken from `load` afterwards), so the
    /// overlap override has to be in here to have any effect, and has to be valid for the
    /// window announced with it.
    static func defaultCapabilities(
        environment: [String: String],
        warn: (String) -> Void = { message in
            FileHandle.standardError.write(Data("sagascript-engine-host: \(message)\n".utf8))
        }
    ) -> HostCapabilities {
        let announcedWindow = HostCapabilities().preferredWindowSeconds
        return HostCapabilities(
            preferredWindowSeconds: announcedWindow,
            preferredOverlapSeconds: overlapOverride(
                environment: environment, window: announcedWindow, warn: warn
            ) ?? 2,
            maxInFlight: configuredMaxInFlight(environment: environment)
        )
    }

    private static var defaultCapabilities: HostCapabilities {
        defaultCapabilities(environment: ProcessInfo.processInfo.environment)
    }

    private func tuningUnits(_ variable: String, default fallback: MLComputeUnits) throws -> MLComputeUnits {
        guard let value = ProcessInfo.processInfo.environment[variable] else { return fallback }
        return try makeComputeUnits(value)
    }

    private func makeComputeUnits(_ name: String) throws -> MLComputeUnits {
        switch name {
        case "ane": return .cpuAndNeuralEngine
        case "gpu": return .cpuAndGPU
        case "cpu": return .cpuOnly
        case "all": return .all
        default:
            throw EngineHostError(code: .badRequest, message: "compute_units must be ane, gpu, cpu, or all")
        }
    }

    private struct PreparedComponents {
        let paths: [String: URL]
        let vocabularyURL: URL
        let compiled: Bool

        subscript(_ name: String) -> URL? { paths[name] }
    }

    private func prepareComponents(sourceURL: URL, modelID: String) throws -> PreparedComponents {
        let names = ["Preprocessor", "Encoder", "Decoder", "JointDecisionv3"]
        var paths: [String: URL] = [:]
        var packages: [String: URL] = [:]
        for name in names {
            if let compiled = findComponent(named: name, suffix: "mlmodelc", in: sourceURL) {
                paths[name] = compiled
            } else if let package = findComponent(named: name, suffix: "mlpackage", in: sourceURL) {
                packages[name] = package
            } else {
                throw EngineHostError(code: .modelMissing, message: "Missing \(name).mlmodelc or \(name).mlpackage")
            }
        }
        guard let vocabularyURL = findVocabulary(in: sourceURL) else {
            throw EngineHostError(code: .modelMissing, message: "Missing parakeet_vocab.json")
        }
        guard !packages.isEmpty else {
            return PreparedComponents(paths: paths, vocabularyURL: vocabularyURL, compiled: false)
        }

        // Compiled models are tied to the OS/Core ML version that produced them.
        var parts = [modelID, "os:\(ProcessInfo.processInfo.operatingSystemVersionString)"]
        for name in names {
            if let path = paths[name] {
                parts.append("\(name):\(try hashURL(path))")
            }
            if let path = packages[name] {
                parts.append("\(name):\(try hashURL(path))")
            }
        }
        parts.append("vocab:\(try hashURL(vocabularyURL))")
        let key = sha256Data(Data(parts.sorted().joined(separator: "\n").utf8))
        try? FileManager.default.createDirectory(at: cacheDirectory, withIntermediateDirectories: true)
        let cache = CompiledModelCache(root: cacheDirectory) { try MLModel.compileModel(at: $0) }
        cache.removeStaleScratch()
        let prepared = try cache.prepare(key: key, packages: packages, required: Array(packages.keys))
        for name in packages.keys { paths[name] = cache.modelURL(key: key, name: name) }
        return PreparedComponents(paths: paths, vocabularyURL: vocabularyURL, compiled: prepared.compiled)
    }

    private func findComponent(named name: String, suffix: String, in directory: URL) -> URL? {
        guard let enumerator = FileManager.default.enumerator(
            at: directory,
            includingPropertiesForKeys: [.isDirectoryKey],
            options: [.skipsHiddenFiles]
        ) else { return nil }
        for case let url as URL in enumerator {
            guard url.lastPathComponent == "\(name).\(suffix)" else { continue }
            return url
        }
        return nil
    }

    private func findVocabulary(in directory: URL) -> URL? {
        guard let enumerator = FileManager.default.enumerator(at: directory, includingPropertiesForKeys: nil) else {
            return nil
        }
        for case let url as URL in enumerator where url.lastPathComponent == "parakeet_vocab.json" {
            return url
        }
        return nil
    }

    private func hashURL(_ unresolvedURL: URL) throws -> String {
        let url = unresolvedURL.resolvingSymlinksInPath()
        var isDirectory: ObjCBool = false
        guard FileManager.default.fileExists(atPath: url.path, isDirectory: &isDirectory) else {
            throw EngineHostError(code: .modelMissing, message: "Missing model component: \(url.path)")
        }
        if !isDirectory.boolValue { return try sha256File(url) }
        guard let enumerator = FileManager.default.enumerator(at: url, includingPropertiesForKeys: [.isDirectoryKey]) else {
            throw EngineHostError(code: .modelLoadFailed, message: "Cannot enumerate model component: \(url.path)")
        }
        let files = enumerator.compactMap { $0 as? URL }.filter { candidate in
            var childDirectory: ObjCBool = false
            return FileManager.default.fileExists(atPath: candidate.path, isDirectory: &childDirectory) && !childDirectory.boolValue
        }.sorted { $0.path < $1.path }
        var entries = Data()
        for file in files {
            entries.append(contentsOf: file.path.replacingOccurrences(of: url.path + "/", with: "").utf8)
            entries.append(0)
            entries.append(contentsOf: try sha256File(file).utf8)
            entries.append(0)
        }
        return sha256Data(entries)
    }

    private func loadVocabulary(at url: URL) throws -> [Int: String] {
        let data = try Data(contentsOf: url)
        guard let object = try JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            throw EngineHostError(code: .modelLoadFailed, message: "Vocabulary is not a JSON object")
        }
        var vocabulary: [Int: String] = [:]
        for (key, value) in object {
            guard let id = Int(key), let text = value as? String else {
                throw EngineHostError(code: .modelLoadFailed, message: "Vocabulary contains an invalid entry")
            }
            vocabulary[id] = text
        }
        guard !vocabulary.isEmpty else {
            throw EngineHostError(code: .modelLoadFailed, message: "Vocabulary is empty")
        }
        return normalizedVocabulary(vocabulary)
    }

    private func makeLoadedModel(
        preprocessor: MLModel,
        encoder: MLModel,
        decoder: MLModel,
        joint: MLModel,
        vocabulary: [Int: String],
        modelID: String,
        encoderComputeUnits: MLComputeUnits
    ) throws -> LoadedModel {
        guard let windowSamples = Self.preprocessorWindowSamples(preprocessor), windowSamples > 0 else {
            throw EngineHostError(code: .modelLoadFailed, message: "Preprocessor audio_signal shape is unavailable")
        }
        guard let encoderShape = shape(of: encoder, output: "encoder"), encoderShape.count == 3 else {
            throw EngineHostError(code: .modelLoadFailed, message: "Encoder output shape is unavailable")
        }
        let encoderHidden = encoderShape.dropFirst().map(\.intValue).max() ?? 0
        let encoderFrames = encoderShape.dropFirst().map(\.intValue).min() ?? 0
        guard encoderHidden > 0, encoderFrames > 0 else {
            throw EngineHostError(code: .modelLoadFailed, message: "Encoder output shape is invalid")
        }
        guard let stateShape = shape(of: decoder, input: "h_in"), stateShape.count == 3,
              let decoderLayers = stateShape.first?.intValue,
              let decoderHidden = stateShape.last?.intValue,
              decoderLayers > 0, decoderHidden > 0 else {
            throw EngineHostError(code: .modelLoadFailed, message: "Decoder h_in shape is unavailable")
        }
        // Parakeet-TDT-v3 stores the 8192 regular SentencePiece entries in
        // parakeet_vocab.json; the transducer blank is the following class
        // and is intentionally absent from the vocabulary file.
        guard let maxVocabularyID = vocabulary.keys.max() else {
            throw EngineHostError(code: .modelLoadFailed, message: "Vocabulary is empty")
        }
        let blankID = maxVocabularyID + 1
        let windowSeconds = Double(windowSamples) / 16_000
        return LoadedModel(
            preprocessor: preprocessor,
            encoder: encoder,
            decoder: decoder,
            joint: joint,
            vocabulary: vocabulary,
            modelID: modelID,
            windowSamples: windowSamples,
            windowSeconds: windowSeconds,
            // Parakeet's conformer subsampling is eight 10 ms mel hops. The
            // output frame count is ceil-based (188 frames for a 15 s input),
            // so dividing the fixed window by that count would make every
            // seam drift by one frame over time. Derive the frame count from
            // the model, but retain the architecture's 80 ms frame clock.
            frameSeconds: 0.08,
            encoderFrames: encoderFrames,
            encoderHidden: encoderHidden,
            decoderLayers: decoderLayers,
            decoderHidden: decoderHidden,
            blankID: blankID,
            encoderMelPrecision: try floatPrecision(of: encoder, input: "mel", model: "Encoder"),
            encoderComputeUnits: encoderComputeUnits
        )
    }

    /// The audio window the preprocessor accepts, in samples. A fixed-shape
    /// model states it in `shape`; a flexible-shape one (the Norwegian export:
    /// default `[1, 1]`, range `[1, 240000]`) reports its default there, so the
    /// window is the upper bound of the last dimension's allowed sizes.
    static func preprocessorWindowSamples(_ model: MLModel) -> Int? {
        guard let constraint = model.modelDescription.inputDescriptionsByName["audio_signal"]?.multiArrayConstraint,
              constraint.shape.count >= 2 else { return nil }
        let range = constraint.shapeConstraint.sizeRangeForDimension.last?.rangeValue
        return windowSamples(
            defaultLast: constraint.shape.last?.intValue,
            rangeUpperBound: constraint.shapeConstraint.type == .range
                ? range.flatMap { Self.inclusiveUpperBound(location: $0.location, length: $0.length) } : nil,
            enumeratedLasts: constraint.shapeConstraint.type == .enumerated
                ? constraint.shapeConstraint.enumeratedShapes.compactMap { $0.last?.intValue } : []
        )
    }

    /// The inclusive upper bound of a Core ML size range (`location` is the
    /// smallest allowed size, `length` the count of allowed sizes). An unbounded
    /// range reports a huge length: that is no window, so it yields nil rather
    /// than overflowing.
    static func inclusiveUpperBound(location: Int, length: Int) -> Int? {
        let (sum, overflow) = location.addingReportingOverflow(length)
        guard !overflow, length > 0, sum - 1 <= 60 * 16_000 else { return nil }
        return sum - 1
    }

    /// The pure decision behind `preprocessorWindowSamples`: the largest size
    /// the input allows, never smaller than its default shape.
    static func windowSamples(defaultLast: Int?, rangeUpperBound: Int?, enumeratedLasts: [Int]) -> Int? {
        let candidates = [defaultLast, rangeUpperBound].compactMap { $0 } + enumeratedLasts
        return candidates.max()
    }

    private func shape(of model: MLModel, input name: String) -> [NSNumber]? {
        model.modelDescription.inputDescriptionsByName[name]?.multiArrayConstraint?.shape
    }

    private func shape(of model: MLModel, output name: String) -> [NSNumber]? {
        model.modelDescription.outputDescriptionsByName[name]?.multiArrayConstraint?.shape
    }

    private func makeFloatArray(_ values: [Float]) throws -> MLMultiArray {
        let result = try MLMultiArray(shape: [1, NSNumber(value: values.count)] as [NSNumber], dataType: .float32)
        let pointer = result.dataPointer.bindMemory(to: Float.self, capacity: values.count)
        values.withUnsafeBufferPointer { source in
            pointer.update(from: source.baseAddress!, count: values.count)
        }
        return result
    }

    private func makeIntArray(_ values: [Int]) throws -> MLMultiArray {
        let result = try MLMultiArray(shape: [NSNumber(value: values.count)] as [NSNumber], dataType: .int32)
        let pointer = result.dataPointer.bindMemory(to: Int32.self, capacity: values.count)
        for (index, value) in values.enumerated() { pointer[index] = Int32(value) }
        return result
    }

    private func intValue(_ provider: MLFeatureProvider, name: String, fallback: Int) -> Int {
        guard let array = provider.featureValue(for: name)?.multiArrayValue, array.count > 0 else { return fallback }
        return Int(array.dataPointer.bindMemory(to: Int32.self, capacity: array.count)[0])
    }

    private func readSamples(request: WindowRequest, paddedTo count: Int) throws -> [Float] {
        let byteOffset = request.offsetSamples.multipliedReportingOverflow(by: 4)
        let byteCount = request.numSamples.multipliedReportingOverflow(by: 4)
        guard !byteOffset.overflow, !byteCount.overflow else {
            throw EngineHostError(code: .badRequest, message: "PCM range is too large")
        }
        let handle: FileHandle
        do { handle = try FileHandle(forReadingFrom: URL(fileURLWithPath: request.pcmPath)) }
        catch { throw EngineHostError(code: .badRequest, message: "Cannot open pcm_path: \(error.localizedDescription)") }
        defer { try? handle.close() }
        do {
            handle.seek(toFileOffset: UInt64(byteOffset.partialValue))
            guard let data = try handle.read(upToCount: byteCount.partialValue), data.count == byteCount.partialValue else {
                throw EngineHostError(code: .badRequest, message: "pcm_path does not contain the requested range")
            }
            var samples = [Float](repeating: 0, count: count)
            data.withUnsafeBytes { raw in
                let bytes = raw.bindMemory(to: UInt8.self)
                for index in 0..<request.numSamples {
                    let base = index * 4
                    let bits = UInt32(bytes[base])
                        | UInt32(bytes[base + 1]) << 8
                        | UInt32(bytes[base + 2]) << 16
                        | UInt32(bytes[base + 3]) << 24
                    samples[index] = Float(bitPattern: bits)
                }
            }
            return samples
        } catch let error as EngineHostError {
            throw error
        } catch {
            throw EngineHostError(code: .badRequest, message: "Cannot read pcm_path: \(error.localizedDescription)")
        }
    }

    private func decode(
        encoderOutput: MLMultiArray,
        sequenceLength: Int,
        loaded: LoadedModel,
        realAudioSeconds: Double,
        boost: BoostConfig?,
        traceWindow: Int = -1,
        isCancelled: @escaping () -> Bool
    ) throws -> (tokens: [TranscriptionToken], boostActive: Bool?, boostReason: String?, boostMicroseconds: Int) {
        let actualFrameCount = min(
            sequenceLength,
            max(1, Int(ceil(realAudioSeconds / loaded.frameSeconds)))
        )
        var boostMicroseconds = 0
        var biasing: (trie: BoostTrie, params: BiasParams)?
        if let boost {
            let built = loaded.boostTries.trie(for: boost, vocabulary: loaded.vocabulary, blankID: loaded.blankID)
            boostMicroseconds = built.1
            biasing = (built.0, BiasParams.fromEnvironment(weight: boost.weight))
        }
        let session = try TdtDecodeSession(
            decoder: loaded.decoder,
            joint: loaded.joint,
            blankID: loaded.blankID,
            encoderHidden: loaded.encoderHidden,
            decoderHidden: loaded.decoderHidden,
            decoderLayers: loaded.decoderLayers,
            bias: biasing
        )
        // A full-sized request is normally an interior sliding-window chunk;
        // its caller will merge it with the next window. Only a short final
        // request gets the reference decoder's end-of-chunk flush.
        let isFinalWindow = realAudioSeconds < loaded.windowSeconds - 0.000_001
        let emissions = try session.decode(
            encoderOutput: encoderOutput,
            sequenceLength: sequenceLength,
            actualFrames: actualFrameCount,
            isLastChunk: isFinalWindow,
            isCancelled: isCancelled
        )
        if StageTrace.enabled {
            StageTrace.emit("dec_calls", window: traceWindow, [
                ("dec_n", session.traceDecoderCalls), ("dec_ns", session.traceDecoderNanos),
                ("joint_n", session.traceJointCalls), ("joint_ns", session.traceJointNanos),
            ])
        }
        let tokens: [TranscriptionToken] = emissions.compactMap { emission in
            let correctedFrame = max(0, emission.frame - 1)
            let start = Double(correctedFrame) * loaded.frameSeconds
            guard start < realAudioSeconds, let text = loaded.vocabulary[emission.id], !text.isEmpty else { return nil }
            return TranscriptionToken(
                id: emission.id,
                text: text,
                start: start,
                duration: max(loaded.frameSeconds, Double(emission.duration) * loaded.frameSeconds),
                confidence: emission.confidence
            )
        }
        return (tokens, boost == nil ? nil : session.boostActive, boost == nil ? nil : session.boostReason, boostMicroseconds)
    }

    private func checkCancelled(_ isCancelled: () -> Bool) throws {
        if isCancelled() { throw EngineHostError(code: .cancelled, message: "Transcription was cancelled") }
    }
}

/// SentencePiece marks a word start with `▁` (our conversions keep it); FluidInference's
/// Parakeet vocabulary, which Klang's compiled Core ML builds ship, writes a plain space
/// instead. Normalizing to `▁` gives every model the same token text, so word grouping and
/// context biasing (which segments words as `▁` + pieces) work alike.
func normalizedVocabulary(_ vocabulary: [Int: String]) -> [Int: String] {
    vocabulary.mapValues { piece in
        piece.hasPrefix(" ") ? "\u{2581}" + piece.dropFirst() : piece
    }
}
