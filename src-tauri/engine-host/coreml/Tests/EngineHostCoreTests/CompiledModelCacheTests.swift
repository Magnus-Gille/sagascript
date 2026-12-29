import CoreML
import Foundation
import Testing
@testable import SagascriptEngineHostCore

private let names = ["Preprocessor", "Encoder", "Decoder", "JointDecisionv3"]

private func makeRoot() throws -> URL {
    let root = FileManager.default.temporaryDirectory
        .appendingPathComponent("engine-host-cache-test-\(UUID().uuidString)", isDirectory: true)
    try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
    return root
}

private func makePackages(in root: URL) throws -> [String: URL] {
    var result: [String: URL] = [:]
    for name in names {
        let package = root.appendingPathComponent("src/\(name).mlpackage", isDirectory: true)
        try FileManager.default.createDirectory(at: package, withIntermediateDirectories: true)
        result[name] = package
    }
    return result
}

/// A fake compiler that writes a whole `.mlmodelc` into a temp directory, like Core ML does.
private final class FakeCompiler {
    private let lock = NSLock()
    private(set) var compiled: [String] = []
    var failOn: String?

    func compile(_ package: URL) throws -> URL {
        let name = package.deletingPathExtension().lastPathComponent
        lock.lock(); compiled.append(name); lock.unlock()
        if name == failOn { throw EngineHostError(code: .modelLoadFailed, message: "boom \(name)") }
        let output = FileManager.default.temporaryDirectory
            .appendingPathComponent("fake-compile-\(UUID().uuidString)/\(name).mlmodelc", isDirectory: true)
        try FileManager.default.createDirectory(at: output, withIntermediateDirectories: true)
        try Data([1, 2, 3]).write(to: output.appendingPathComponent("coremldata.bin"))
        return output
    }
}

@Test func cacheCompilesOnceThenReuses() throws {
    let root = try makeRoot(); defer { try? FileManager.default.removeItem(at: root) }
    let packages = try makePackages(in: root)
    let compiler = FakeCompiler()
    let cacheRoot = root.appendingPathComponent("cache")
    let cache = CompiledModelCache(root: cacheRoot, compile: compiler.compile)

    let first = try cache.prepare(key: "k", packages: packages, required: names)
    #expect(first.compiled)
    #expect(compiler.compiled.sorted() == names.sorted())
    #expect(cache.isComplete(key: "k"))
    for name in names { #expect(CompiledModelCache.isCompiledModel(cache.modelURL(key: "k", name: name))) }

    let second = try cache.prepare(key: "k", packages: packages, required: names)
    #expect(!second.compiled)
    #expect(compiler.compiled.count == 4)  // nothing recompiled
    #expect(second.directory == first.directory)
    // No scratch directories are left in the cache root.
    let entries = try FileManager.default.contentsOfDirectory(atPath: cacheRoot.path)
    #expect(entries == ["k"])
}

@Test func interruptedCompilationLeavesNoMarkerAndResumes() throws {
    let root = try makeRoot(); defer { try? FileManager.default.removeItem(at: root) }
    let packages = try makePackages(in: root)
    let compiler = FakeCompiler()
    compiler.failOn = "JointDecisionv3"
    let cache = CompiledModelCache(root: root.appendingPathComponent("cache"), compile: compiler.compile)

    #expect(throws: EngineHostError.self) { try cache.prepare(key: "k", packages: packages, required: names) }
    #expect(!cache.isComplete(key: "k"))
    #expect(!CompiledModelCache.isCompiledModel(cache.modelURL(key: "k", name: "JointDecisionv3")))
    let done = names.filter { CompiledModelCache.isCompiledModel(cache.modelURL(key: "k", name: $0)) }
    #expect(done.sorted() == ["Decoder", "Encoder"])  // models finished before the failure are kept
    let leftovers = try FileManager.default.contentsOfDirectory(atPath: root.appendingPathComponent("cache").path)
        .filter { $0.hasPrefix(CompiledModelCache.scratchPrefix) }
    #expect(leftovers.isEmpty)

    compiler.failOn = nil
    let before = compiler.compiled.count
    let retry = try cache.prepare(key: "k", packages: packages, required: names)
    #expect(retry.compiled)
    #expect(compiler.compiled.count - before == 2)  // only JointDecisionv3 and Preprocessor
    #expect(cache.isComplete(key: "k"))
}

@Test func legacyPartialDirectoryWithoutMarkerIsCompleted() throws {
    let root = try makeRoot(); defer { try? FileManager.default.removeItem(at: root) }
    let packages = try makePackages(in: root)
    let compiler = FakeCompiler()
    let cache = CompiledModelCache(root: root.appendingPathComponent("cache"), compile: compiler.compile)
    // Only Decoder present (as the old host left it), plus a torn Encoder without coremldata.bin.
    let decoder = cache.modelURL(key: "k", name: "Decoder")
    try FileManager.default.createDirectory(at: decoder, withIntermediateDirectories: true)
    try Data([9]).write(to: decoder.appendingPathComponent("coremldata.bin"))
    let torn = cache.modelURL(key: "k", name: "Encoder")
    try FileManager.default.createDirectory(at: torn, withIntermediateDirectories: true)

    let result = try cache.prepare(key: "k", packages: packages, required: names)
    #expect(result.compiled)
    #expect(compiler.compiled.sorted() == ["Encoder", "JointDecisionv3", "Preprocessor"])
    #expect(cache.isComplete(key: "k"))
}

@Test func markerWithMissingModelTriggersRecompile() throws {
    let root = try makeRoot(); defer { try? FileManager.default.removeItem(at: root) }
    let packages = try makePackages(in: root)
    let compiler = FakeCompiler()
    let cache = CompiledModelCache(root: root.appendingPathComponent("cache"), compile: compiler.compile)
    _ = try cache.prepare(key: "k", packages: packages, required: names)
    try FileManager.default.removeItem(at: cache.modelURL(key: "k", name: "Encoder"))
    let again = try cache.prepare(key: "k", packages: packages, required: names)
    #expect(again.compiled)
    #expect(compiler.compiled.count == 5)
}

@Test func staleScratchIsRemoved() throws {
    let root = try makeRoot(); defer { try? FileManager.default.removeItem(at: root) }
    let cacheRoot = root.appendingPathComponent("cache")
    let scratch = cacheRoot.appendingPathComponent(CompiledModelCache.scratchPrefix + "old", isDirectory: true)
    try FileManager.default.createDirectory(at: scratch, withIntermediateDirectories: true)
    let cache = CompiledModelCache(root: cacheRoot, compile: FakeCompiler().compile)
    cache.removeStaleScratch(olderThan: -1)
    #expect(!FileManager.default.fileExists(atPath: scratch.path))
}

@Test func halfConversionMatchesFloat16() {
    #if arch(arm64)
    let samples: [Float] = [
        0, -0.0, 1, -1, 0.1, 3.14159, 65504, 70000, -70000,
        1e-5, 6e-8, 1e-9, -1e-9, -2.5e-6, .infinity, -.infinity, 0.33333334,
        // Round-to-nearest-even halfway cases (ULP at 1.0 in float16 is 2^-10)
        1.0 + 0x1p-11, 1.0 + 3 * 0x1p-11,
        // Halfway between 0 and smallest subnormal (2^-24)
        0x1p-25, 3 * 0x1p-25,
    ]
    for value in samples {
        let expected = Float16(value)
        #expect(floatToHalf(value) == expected.bitPattern, "value=\(value)")
        #expect(halfToFloat(expected.bitPattern).bitPattern == Float(expected).bitPattern, "bits=\(expected.bitPattern)")
    }
    #endif
    #expect(halfToFloat(0x0000).bitPattern == Float(0.0).bitPattern)
    #expect(halfToFloat(0x8000).bitPattern == Float(-0.0).bitPattern)
    #expect(halfToFloat(0x0001) == 0x1p-24)
    #expect(halfToFloat(0x8001) == -0x1p-24)
    #expect(halfToFloat(0x7C00) == .infinity)
    #expect(halfToFloat(0xFC00) == -.infinity)
    #expect(halfToFloat(0x3C00) == 1)
    #expect(floatToHalf(Float.nan) & 0x7C00 == 0x7C00)
    #expect(halfToFloat(0x7E00).isNaN)
    #expect(floatToHalf(-70000) == 0xFC00)
    #expect(floatToHalf(-1e-9) == 0x8000)
}

private func makeCustomStridedArray<T: BitwiseCopyable>(
    shape: [Int],
    strides: [Int],
    dataType: MLMultiArrayDataType,
    storageCount: Int,
    fill: T
) throws -> (array: MLMultiArray, buffer: UnsafeMutablePointer<T>) {
    let buffer = UnsafeMutablePointer<T>.allocate(capacity: storageCount)
    buffer.initialize(repeating: fill, count: storageCount)
    do {
        let array = try MLMultiArray(
            dataPointer: buffer,
            shape: shape.map { NSNumber(value: $0) },
            dataType: dataType,
            strides: strides.map { NSNumber(value: $0) },
            deallocator: { raw in
                raw.deallocate()
            }
        )
        return (array, buffer)
    } catch {
        buffer.deallocate()
        throw error
    }
}

@Test func encoderFramesReadsFloat16Output() throws {
    let array = try makeAlignedArray(shape: [1, 4, 3], dataType: .float16)
    let pointer = array.dataPointer.bindMemory(to: UInt16.self, capacity: array.count)
    let strides = array.strides.map(\.intValue)
    for hidden in 0..<4 { for time in 0..<3 { pointer[hidden * strides[1] + time * strides[2]] = floatToHalf(Float(hidden * 10 + time)) } }
    let frames = try EncoderFrames(array, validLength: 3, hiddenSize: 4)
    var destination = [Float](repeating: 0, count: 4)
    destination.withUnsafeMutableBufferPointer { frames.copyFrame(1, to: $0.baseAddress!, stride: 1) }
    #expect(destination == [1, 11, 21, 31])

    // ... and into a float16 destination (float16 joint input).
    let step = try makeAlignedArray(shape: [1, 4, 1], dataType: .float16)
    frames.copyFrame(2, to: FloatVectorDestination(step, precision: .float16, axis: 1))
    let stepPointer = step.dataPointer.bindMemory(to: UInt16.self, capacity: step.count)
    let stepStride = step.strides[1].intValue
    #expect((0..<4).map { halfToFloat(stepPointer[$0 * stepStride]) } == [2, 12, 22, 32])
}

@Test func encoderFramesReadsBothAxisOrdersInFloat32AndFloat16() throws {
    // [1, T=3, H=4] float32: explicit dense strides exercise the contiguous copy path.
    let thF32 = try makeCustomStridedArray(shape: [1, 3, 4], strides: [12, 4, 1], dataType: .float32, storageCount: 12, fill: Float(0))
    for time in 0..<3 { for hidden in 0..<4 { thF32.buffer[time * 4 + hidden] = Float(hidden * 10 + time) } }
    let thF32Frames = try EncoderFrames(thF32.array, validLength: 3, hiddenSize: 4)
    #expect(thF32Frames.count == 3)
    let denseDest = try MLMultiArray(shape: [1, 4, 1], dataType: .float32)
    thF32Frames.copyFrame(2, to: FloatVectorDestination(denseDest, precision: .float32, axis: 1))
    let densePtr = denseDest.dataPointer.bindMemory(to: Float.self, capacity: denseDest.count)
    let denseStride = denseDest.strides[1].intValue
    #expect((0..<4).map { densePtr[$0 * denseStride] } == [2, 12, 22, 32])

    // [1, T=3, H=4] float16 -> float32 and float16 destinations.
    let thF16 = try MLMultiArray(shape: [1, 3, 4], dataType: .float16)
    let thF16Ptr = thF16.dataPointer.bindMemory(to: UInt16.self, capacity: thF16.count)
    let thF16Strides = thF16.strides.map(\.intValue)
    for time in 0..<3 { for hidden in 0..<4 { thF16Ptr[time * thF16Strides[1] + hidden * thF16Strides[2]] = floatToHalf(Float(hidden * 10 + time) + 0.5) } }
    let thF16Frames = try EncoderFrames(thF16, validLength: 3, hiddenSize: 4)
    #expect(thF16Frames.count == 3)
    var f32Out = [Float](repeating: -99, count: 4)
    f32Out.withUnsafeMutableBufferPointer { thF16Frames.copyFrame(1, to: $0.baseAddress!, stride: 1) }
    #expect(f32Out == [1.5, 11.5, 21.5, 31.5])
    let halfDest = try makeAlignedArray(shape: [1, 4, 1], dataType: .float16)
    thF16Frames.copyFrame(0, to: FloatVectorDestination(halfDest, precision: .float16, axis: 1))
    let halfDestPtr = halfDest.dataPointer.bindMemory(to: UInt16.self, capacity: halfDest.count)
    let halfDestStride = halfDest.strides[1].intValue
    #expect((0..<4).map { halfToFloat(halfDestPtr[$0 * halfDestStride]) } == [0.5, 10.5, 20.5, 30.5])

    // [1, H=4, T=3] float32 -> float16 cross-precision copy.
    let htF32 = try makeAlignedArray(shape: [1, 4, 3], dataType: .float32)
    let htF32Ptr = htF32.dataPointer.bindMemory(to: Float.self, capacity: htF32.count)
    let htStrides = htF32.strides.map(\.intValue)
    for hidden in 0..<4 { for time in 0..<3 { htF32Ptr[hidden * htStrides[1] + time * htStrides[2]] = Float(hidden * 10 + time) - 0.5 } }
    let htF32Frames = try EncoderFrames(htF32, validLength: 3, hiddenSize: 4)
    htF32Frames.copyFrame(2, to: FloatVectorDestination(halfDest, precision: .float16, axis: 1))
    #expect((0..<4).map { halfToFloat(halfDestPtr[$0 * halfDestStride]) } == [1.5, 11.5, 21.5, 31.5])

    // Square shape [1, 4, 4]: pins the intended production tie-break (hidden axis = 1, time axis = 2).
    let square = try MLMultiArray(shape: [1, 4, 4], dataType: .float32)
    let squarePtr = square.dataPointer.bindMemory(to: Float.self, capacity: square.count)
    let squareStrides = square.strides.map(\.intValue)
    for hidden in 0..<4 { for time in 0..<4 { squarePtr[hidden * squareStrides[1] + time * squareStrides[2]] = Float(hidden * 100 + time) } }
    let squareFrames = try EncoderFrames(square, validLength: 4, hiddenSize: 4)
    var squareOut = [Float](repeating: 0, count: 4)
    squareOut.withUnsafeMutableBufferPointer { squareFrames.copyFrame(3, to: $0.baseAddress!, stride: 1) }
    #expect(squareOut == [3, 103, 203, 303])
}

@Test func encoderFramesRespectsNonUnitStridesAndDestinationStrides() throws {
    // [1, H=3, T=2] float32 with non-unit hidden and time strides plus sentinel padding.
    let htF32 = try makeCustomStridedArray(shape: [1, 3, 2], strides: [100, 11, 3], dataType: .float32, storageCount: 100, fill: Float(-999))
    for hidden in 0..<3 { for time in 0..<2 { htF32.buffer[hidden * 11 + time * 3] = Float(hidden * 10 + time) } }
    let htF32Frames = try EncoderFrames(htF32.array, validLength: 2, hiddenSize: 3)
    var stridedOut = [Float](repeating: -777, count: 6)
    stridedOut.withUnsafeMutableBufferPointer { htF32Frames.copyFrame(1, to: $0.baseAddress!, stride: 2) }
    #expect(stridedOut == [1, -777, 11, -777, 21, -777])

    // [1, T=2, H=3] float16 with non-unit hidden and time strides into a strided float32 destination.
    let thF16 = try makeCustomStridedArray(shape: [1, 2, 3], strides: [100, 17, 5], dataType: .float16, storageCount: 100, fill: floatToHalf(-999))
    for time in 0..<2 { for hidden in 0..<3 { thF16.buffer[time * 17 + hidden * 5] = floatToHalf(Float(hidden * 10 + time) + 0.25) } }
    let thF16Frames = try EncoderFrames(thF16.array, validLength: 2, hiddenSize: 3)
    let dest = try makeCustomStridedArray(shape: [1, 3, 1], strides: [40, 4, 1], dataType: .float32, storageCount: 40, fill: Float(-555))
    thF16Frames.copyFrame(1, to: FloatVectorDestination(dest.array, precision: .float32, axis: 1))
    withExtendedLifetime(dest.array) {
        #expect((0..<3).map { dest.buffer[$0 * 4] } == [1.25, 11.25, 21.25])
        #expect(dest.buffer[1] == -555 && dest.buffer[5] == -555)
    }
}

@Test func encoderFramesClampsValidLengthAndHandlesEmptyWindow() throws {
    let array = try MLMultiArray(shape: [1, 4, 3], dataType: .float32)
    #expect(try EncoderFrames(array, validLength: 99, hiddenSize: 4).count == 3)
    #expect(try EncoderFrames(array, validLength: 0, hiddenSize: 4).count == 0)

    let empty = try makeCustomStridedArray(shape: [1, 4, 0], strides: [4, 1, 1], dataType: .float32, storageCount: 4, fill: Float(0))
    #expect(try EncoderFrames(empty.array, validLength: 3, hiddenSize: 4).count == 0)
}

@Test func encoderFramesErrorNamesFeatureShapeAndDtype() throws {
    let array = try MLMultiArray(shape: [1, 4, 3], dataType: .double)
    do {
        _ = try EncoderFrames(array, validLength: 3, hiddenSize: 4)
        Issue.record("expected an error")
    } catch let error as EngineHostError {
        #expect(error.code == .engine)
        #expect(!error.retryable)
        #expect(error.message.contains("'encoder'"))
        #expect(error.message.contains("[1, 4, 3]"))
        #expect(error.message.contains("float64"))
    }
}

@Test func encoderFramesRejectsInvalidRankBatchHiddenDtypeAndStrides() throws {
    func expectEngineError(_ array: MLMultiArray, hiddenSize: Int, containing fragments: [String], label: String) {
        do {
            _ = try EncoderFrames(array, validLength: 1, hiddenSize: hiddenSize)
            Issue.record("expected error for \(label)")
        } catch let error as EngineHostError {
            #expect(error.code == .engine, "\(label): wrong code \(error.code)")
            #expect(!error.retryable, "\(label): must not be retryable")
            for fragment in fragments {
                #expect(error.message.contains(fragment), "\(label): '\(error.message)' missing '\(fragment)'")
            }
        } catch {
            Issue.record("\(label): unexpected error \(error)")
        }
    }

    // Invalid rank (2D and 4D)
    expectEngineError(try MLMultiArray(shape: [4, 3], dataType: .float32), hiddenSize: 4, containing: ["'encoder'", "unexpected layout", "[4, 3]", "float32"], label: "rank2")
    expectEngineError(try MLMultiArray(shape: [1, 1, 4, 3], dataType: .float32), hiddenSize: 4, containing: ["'encoder'", "unexpected layout", "[1, 1, 4, 3]", "float32"], label: "rank4")
    // Invalid batch (2 and 0)
    expectEngineError(try MLMultiArray(shape: [2, 4, 3], dataType: .float32), hiddenSize: 4, containing: ["'encoder'", "unexpected layout", "[2, 4, 3]"], label: "batch2")
    let zeroBatch = try makeCustomStridedArray(shape: [0, 4, 3], strides: [12, 3, 1], dataType: .float32, storageCount: 1, fill: Float(0))
    expectEngineError(zeroBatch.array, hiddenSize: 4, containing: ["'encoder'", "unexpected layout", "[0, 4, 3]"], label: "batch0")
    // Hidden size mismatch
    expectEngineError(try MLMultiArray(shape: [1, 5, 3], dataType: .float32), hiddenSize: 4, containing: ["'encoder'", "hidden size mismatch", "[1, 5, 3]", "expected 4"], label: "hiddenMismatch")
    // Unsupported dtype (int32)
    expectEngineError(try MLMultiArray(shape: [1, 4, 3], dataType: .int32), hiddenSize: 4, containing: ["'encoder'", "unexpected layout", "[1, 4, 3]", "int32"], label: "int32")
    // Zero and negative strides on hidden and time axes
    for (strides, label) in [([12, 0, 1], "zeroHiddenStride"), ([12, 3, 0], "zeroTimeStride"), ([12, -1, 1], "negativeHiddenStride"), ([12, 3, -2], "negativeTimeStride")] {
        let bad = try makeCustomStridedArray(shape: [1, 4, 3], strides: strides, dataType: .float32, storageCount: 16, fill: Float(0))
        expectEngineError(bad.array, hiddenSize: 4, containing: ["'encoder'", "unexpected strides", "\(strides)", "[1, 4, 3]", "float32"], label: label)
    }
}

@Test func convertedCopiesBetweenPrecisions() throws {
    let source = try MLMultiArray(shape: [1, 2, 3], dataType: .float32)
    for index in 0..<6 { source[index] = NSNumber(value: Float(index) + 0.5) }
    let half = try converted(source, to: .float16, feature: "test")
    #expect(half.dataType == .float16)
    #expect((0..<6).map { half[$0].floatValue } == [0.5, 1.5, 2.5, 3.5, 4.5, 5.5])
    #expect(try converted(source, to: .float32, feature: "test") === source)
    #expect(try converted(half, to: .float16, feature: "test") === half)

    // Strided float16 -> float32 conversion.
    let stridedHalf = try makeCustomStridedArray(shape: [1, 2, 3], strides: [40, 10, 2], dataType: .float16, storageCount: 40, fill: floatToHalf(-1))
    for row in 0..<2 { for col in 0..<3 { stridedHalf.buffer[row * 10 + col * 2] = floatToHalf(Float(row * 10 + col) + 0.25) } }
    let backToFloat = try converted(stridedHalf.array, to: .float32, feature: "mel")
    #expect(backToFloat.dataType == .float32)
    let backValues = (0..<2).flatMap { row in
        (0..<3).map { col in backToFloat[[0, row as NSNumber, col as NSNumber]].floatValue }
    }
    #expect(backValues == [0.25, 1.25, 2.25, 10.25, 11.25, 12.25])

    // Unsupported source dtype fails with EngineHostError(.engine).
    let intArray = try MLMultiArray(shape: [1, 2], dataType: .int32)
    do {
        _ = try converted(intArray, to: .float16, feature: "mel_input")
        Issue.record("expected conversion error")
    } catch let error as EngineHostError {
        #expect(error.code == .engine)
        #expect(!error.retryable)
        #expect(error.message.contains("mel_input"))
        #expect(error.message.contains("[1, 2]"))
        #expect(error.message.contains("int32"))
        #expect(error.message.contains("float16"))
    }
}

@Test func alignedArrayHandlesMultipleOf16AndFloat16() throws {
    let exact = try makeAlignedArray(shape: [1, 4, 16], dataType: .float32)
    #expect(exact.strides.map(\.intValue) == [64, 16, 1])
    #expect(Int(bitPattern: exact.dataPointer) % 64 == 0)

    let half = try makeAlignedArray(shape: [1, 4, 3], dataType: .float16)
    #expect(half.strides.map(\.intValue) == [64, 16, 1])
    #expect(Int(bitPattern: half.dataPointer) % 64 == 0)
    #expect(half.dataType == .float16)
}
