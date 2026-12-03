import Testing
@testable import SagascriptEngineHostCore

/// The Norwegian Pianissimo preprocessor takes a flexible `audio_signal`
/// (default `[1, 1]`, range `[1, 240000]`); reading only the default made the
/// window 1 sample and every request fail with "num_samples exceeds max_window_s".
@Suite struct WindowDetectionTests {
    @Test func flexibleRangeUsesTheUpperBoundNotTheDefault() {
        #expect(CoreMLEngine.windowSamples(defaultLast: 1, rangeUpperBound: 240_000, enumeratedLasts: []) == 240_000)
    }

    @Test func fixedShapeKeepsItsStatedWindow() {
        #expect(CoreMLEngine.windowSamples(defaultLast: 240_000, rangeUpperBound: nil, enumeratedLasts: []) == 240_000)
    }

    @Test func enumeratedShapesUseTheLargest() {
        #expect(CoreMLEngine.windowSamples(defaultLast: 80_000, rangeUpperBound: nil, enumeratedLasts: [80_000, 240_000]) == 240_000)
    }

    @Test func missingShapeInformationIsNil() {
        #expect(CoreMLEngine.windowSamples(defaultLast: nil, rangeUpperBound: nil, enumeratedLasts: []) == nil)
    }

    @Test func rangeOneToTwoFortyThousandEndsAtTwoFortyThousand() {
        #expect(CoreMLEngine.inclusiveUpperBound(location: 1, length: 240_000) == 240_000)
    }

    @Test func unboundedOrEmptyRangesAreNotAWindow() {
        #expect(CoreMLEngine.inclusiveUpperBound(location: 1, length: Int.max) == nil)
        #expect(CoreMLEngine.inclusiveUpperBound(location: 1, length: 0) == nil)
        #expect(CoreMLEngine.inclusiveUpperBound(location: 1, length: 10_000_000) == nil)
    }
}
