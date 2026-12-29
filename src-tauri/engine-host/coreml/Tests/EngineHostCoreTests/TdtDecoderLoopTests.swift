import Testing
@testable import SagascriptEngineHostCore

private struct JointCall: Equatable {
    let frame: Int
    let biasFrame: Int?
}

private struct EmittedEvent: Equatable {
    let token: Int
    let frame: Int
}

private struct ScriptedTdtStepper: TdtStepAdapter {
    private let predictions: [TdtStepPrediction]
    private var nextIndex = 0
    var onJointCall: ((Int, JointCall) -> Void)?

    private(set) var decoderTokens: [Int] = []
    private(set) var jointCalls: [JointCall] = []
    private(set) var emittedEvents: [EmittedEvent] = []

    init(predictions: [TdtStepPrediction], onJointCall: ((Int, JointCall) -> Void)? = nil) {
        self.predictions = predictions
        self.onJointCall = onJointCall
    }

    mutating func runDecoder(token: Int) throws {
        decoderTokens.append(token)
    }

    mutating func runJoint(frame: Int, biasFrame: Int?) throws -> TdtStepPrediction {
        let callIndex = jointCalls.count
        let call = JointCall(frame: frame, biasFrame: biasFrame)
        jointCalls.append(call)
        onJointCall?(callIndex, call)
        guard nextIndex < predictions.count else {
            Issue.record("Scripted predictions exhausted at joint call #\(callIndex) (frame: \(frame), biasFrame: \(String(describing: biasFrame)))")
            throw EngineHostError(code: .engine, message: "Scripted predictions exhausted")
        }
        let prediction = predictions[nextIndex]
        nextIndex += 1
        return prediction
    }

    mutating func didEmit(token: Int, frame: Int) {
        emittedEvents.append(EmittedEvent(token: token, frame: frame))
    }
}

struct TdtDecoderLoopTests {
    private let blankID = 1024

    @Test func degenerateSequenceLengthsReturnEmptyWithoutCallingModel() throws {
        var zeroSeq = ScriptedTdtStepper(predictions: [])
        #expect(try TdtDecodeLoop.decode(
            sequenceLength: 0,
            actualFrames: 10,
            frameCount: 10,
            blankID: blankID,
            isLastChunk: true,
            isCancelled: { false },
            stepper: &zeroSeq
        ).isEmpty)
        #expect(zeroSeq.decoderTokens.isEmpty)
        #expect(zeroSeq.jointCalls.isEmpty)

        var oneSeq = ScriptedTdtStepper(predictions: [])
        #expect(try TdtDecodeLoop.decode(
            sequenceLength: 1,
            actualFrames: 10,
            frameCount: 10,
            blankID: blankID,
            isLastChunk: true,
            isCancelled: { false },
            stepper: &oneSeq
        ).isEmpty)
        #expect(oneSeq.decoderTokens.isEmpty)
        #expect(oneSeq.jointCalls.isEmpty)

        var zeroActual = ScriptedTdtStepper(predictions: [])
        #expect(try TdtDecodeLoop.decode(
            sequenceLength: 5,
            actualFrames: 0,
            frameCount: 5,
            blankID: blankID,
            isLastChunk: true,
            isCancelled: { false },
            stepper: &zeroActual
        ).isEmpty)
        #expect(zeroActual.decoderTokens.isEmpty)
        #expect(zeroActual.jointCalls.isEmpty)
    }

    @Test func normalEmissionsRecordExactTokensFramesDurationsAndDecoderCalls() throws {
        var stepper = ScriptedTdtStepper(predictions: [
            TdtStepPrediction(token: 11, probability: 0.9, duration: 2),
            TdtStepPrediction(token: blankID, probability: 0.8, duration: 1),
            TdtStepPrediction(token: 22, probability: 1.5, duration: 2), // clamped to 1.0
            TdtStepPrediction(token: 33, probability: 0.01, duration: 1), // clamped to 0.1
            TdtStepPrediction(token: 44, probability: .nan, duration: 2), // reaches effectiveLength (8): skipped in main loop
        ])

        let emissions = try TdtDecodeLoop.decode(
            sequenceLength: 10,
            actualFrames: 8,
            frameCount: 10,
            blankID: blankID,
            isLastChunk: false,
            isCancelled: { false },
            stepper: &stepper
        )

        #expect(emissions == [
            TdtEmission(id: 11, frame: 0, duration: 2, confidence: Double(Float(0.9))),
            TdtEmission(id: 22, frame: 3, duration: 2, confidence: 1.0),
            TdtEmission(id: 33, frame: 5, duration: 1, confidence: 0.1),
        ])
        #expect(stepper.jointCalls == [
            JointCall(frame: 0, biasFrame: nil),
            JointCall(frame: 2, biasFrame: nil),
            JointCall(frame: 3, biasFrame: nil),
            JointCall(frame: 5, biasFrame: nil),
            JointCall(frame: 6, biasFrame: nil),
        ])
        #expect(stepper.decoderTokens == [blankID, 11, 22, 33])
        #expect(stepper.emittedEvents == [
            EmittedEvent(token: 11, frame: 0),
            EmittedEvent(token: 22, frame: 3),
            EmittedEvent(token: 33, frame: 5),
        ])
    }

    @Test func blankWithZeroDurationAdvancesFrameWithoutRunningDecoder() throws {
        var stepper = ScriptedTdtStepper(predictions: [
            TdtStepPrediction(token: blankID, probability: 0.9, duration: 0), // frame 0 -> 1, enters blank loop
            TdtStepPrediction(token: blankID, probability: 0.9, duration: 0), // frame 1 -> 2, stays in blank loop
            TdtStepPrediction(token: blankID, probability: 0.9, duration: 2), // frame 2 -> 4, stays in blank loop
            TdtStepPrediction(token: 7, probability: 0.75, duration: 1),      // frame 4 -> 5, emits at frame 4
            TdtStepPrediction(token: blankID, probability: 0.9, duration: 0), // frame 5 -> 6 (exits outer loop)
        ])

        let emissions = try TdtDecodeLoop.decode(
            sequenceLength: 6,
            actualFrames: 6,
            frameCount: 6,
            blankID: blankID,
            isLastChunk: false,
            isCancelled: { false },
            stepper: &stepper
        )

        #expect(emissions == [
            TdtEmission(id: 7, frame: 4, duration: 1, confidence: 0.75),
        ])
        #expect(stepper.jointCalls == [
            JointCall(frame: 0, biasFrame: nil),
            JointCall(frame: 1, biasFrame: nil),
            JointCall(frame: 2, biasFrame: nil),
            JointCall(frame: 4, biasFrame: nil),
            JointCall(frame: 5, biasFrame: nil),
        ])
        #expect(stepper.decoderTokens == [blankID, 7])
        #expect(stepper.emittedEvents == [EmittedEvent(token: 7, frame: 4)])
    }

    @Test func repeatedNonBlankZeroDurationSymbolsAdvanceAfterSecondEmissionOnSameFrame() throws {
        var stepper = ScriptedTdtStepper(predictions: [
            TdtStepPrediction(token: 5, probability: 0.6, duration: 0), // frame 0, stays at 0 (count = 1)
            TdtStepPrediction(token: 6, probability: 0.7, duration: 0), // frame 0, guard forces duration = 1 -> frame 1 (count = 2)
            TdtStepPrediction(token: 7, probability: 0.8, duration: 0), // frame 1, new frame resets count = 1, stays at 1
            TdtStepPrediction(token: 8, probability: 0.9, duration: 0), // frame 1, guard forces duration = 1 -> frame 2
            TdtStepPrediction(token: blankID, probability: 1.0, duration: 2), // frame 2 -> 4 (exits)
        ])

        let emissions = try TdtDecodeLoop.decode(
            sequenceLength: 4,
            actualFrames: 4,
            frameCount: 4,
            blankID: blankID,
            isLastChunk: false,
            isCancelled: { false },
            stepper: &stepper
        )

        #expect(emissions == [
            TdtEmission(id: 5, frame: 0, duration: 0, confidence: Double(Float(0.6))),
            TdtEmission(id: 6, frame: 0, duration: 1, confidence: Double(Float(0.7))),
            TdtEmission(id: 7, frame: 1, duration: 0, confidence: Double(Float(0.8))),
            TdtEmission(id: 8, frame: 1, duration: 1, confidence: Double(Float(0.9))),
        ])
        #expect(stepper.jointCalls.map(\.frame) == [0, 0, 1, 1, 2])
        #expect(stepper.decoderTokens == [blankID, 5, 6, 7, 8])
    }

    @Test func invalidDurationsThrowEngineErrorAcrossAllLoopStages() throws {
        let invalidCases: [(name: String, isLastChunk: Bool, predictions: [TdtStepPrediction], expectedBadBin: Int)] = [
            (
                "outer-negative",
                false,
                [TdtStepPrediction(token: 1, probability: 0.5, duration: -1)],
                -1
            ),
            (
                "outer-above-max",
                false,
                [TdtStepPrediction(token: 1, probability: 0.5, duration: 5)],
                5
            ),
            (
                "blank-advance-invalid",
                false,
                [
                    TdtStepPrediction(token: blankID, probability: 0.9, duration: 0),
                    TdtStepPrediction(token: blankID, probability: 0.9, duration: 6),
                ],
                6
            ),
            (
                "flush-invalid",
                true,
                [
                    TdtStepPrediction(token: blankID, probability: 0.9, duration: 4),
                    TdtStepPrediction(token: 9, probability: 0.9, duration: -2),
                ],
                -2
            ),
        ]

        for testCase in invalidCases {
            var stepper = ScriptedTdtStepper(predictions: testCase.predictions)
            do {
                _ = try TdtDecodeLoop.decode(
                    sequenceLength: 4,
                    actualFrames: 4,
                    frameCount: 4,
                    blankID: blankID,
                    isLastChunk: testCase.isLastChunk,
                    isCancelled: { false },
                    stepper: &stepper
                )
                Issue.record("Expected EngineHostError for case \(testCase.name)")
            } catch let error as EngineHostError {
                #expect(error.code == .engine, "case \(testCase.name)")
                #expect(error.message == "Duration bin index out of range: \(testCase.expectedBadBin)", "case \(testCase.name)")
            }
        }
    }

    @Test func tokenCapStopsMainLoopAtMaxTokensPerChunk() throws {
        let totalPredictions = TdtDecodeLoop.maxTokensPerChunk + 10
        let predictions = (0..<totalPredictions).map {
            TdtStepPrediction(token: 100 + $0, probability: 0.5, duration: 1)
        }
        var stepper = ScriptedTdtStepper(predictions: predictions)

        let emissions = try TdtDecodeLoop.decode(
            sequenceLength: 200,
            actualFrames: 200,
            frameCount: 200,
            blankID: blankID,
            isLastChunk: false,
            isCancelled: { false },
            stepper: &stepper
        )

        #expect(emissions.count == TdtDecodeLoop.maxTokensPerChunk)
        #expect(emissions.first == TdtEmission(id: 100, frame: 0, duration: 1, confidence: 0.5))
        #expect(emissions.last == TdtEmission(id: 100 + TdtDecodeLoop.maxTokensPerChunk - 1, frame: TdtDecodeLoop.maxTokensPerChunk - 1, duration: 1, confidence: 0.5))
        #expect(stepper.jointCalls.count == TdtDecodeLoop.maxTokensPerChunk + 1)
        #expect(stepper.decoderTokens.count == 1 + TdtDecodeLoop.maxTokensPerChunk)
        #expect(stepper.emittedEvents.count == TdtDecodeLoop.maxTokensPerChunk)
    }

    @Test func cancellationDuringBlankAdvanceStopsImmediatelyWithNoExtraEmissions() throws {
        var cancelled = false
        var stepper = ScriptedTdtStepper(
            predictions: [
                TdtStepPrediction(token: blankID, probability: 0.9, duration: 0), // outer call #0 -> enters blank advance
                TdtStepPrediction(token: blankID, probability: 0.9, duration: 0), // inner call #1 -> sets cancelled
                TdtStepPrediction(token: 99, probability: 1.0, duration: 1),      // must never be emitted
            ],
            onJointCall: { index, _ in
                if index == 1 { cancelled = true }
            }
        )

        do {
            _ = try TdtDecodeLoop.decode(
                sequenceLength: 10,
                actualFrames: 10,
                frameCount: 10,
                blankID: blankID,
                isLastChunk: true,
                isCancelled: { cancelled },
                stepper: &stepper
            )
            Issue.record("Expected cancellation error")
        } catch let error as EngineHostError {
            #expect(error == EngineHostError(code: .cancelled, message: "Transcription was cancelled"))
        }

        #expect(stepper.jointCalls == [
            JointCall(frame: 0, biasFrame: nil),
            JointCall(frame: 1, biasFrame: nil),
        ])
        #expect(stepper.decoderTokens == [blankID])
        #expect(stepper.emittedEvents.isEmpty)
    }

    @Test func interiorChunkAndLastChunkFlushProduceDistinctLockedOutcomes() throws {
        let scripted: [TdtStepPrediction] = [
            // Main loop (effectiveLength = 4):
            TdtStepPrediction(token: 10, probability: 0.8, duration: 2), // frame 0 -> 2, emitted
            TdtStepPrediction(token: 20, probability: 0.7, duration: 2), // frame 2 -> 4 (inactive: not emitted in main loop)
            // End-of-audio flush (only reached when isLastChunk == true):
            TdtStepPrediction(token: blankID, probability: 0.9, duration: 0), // step 0: blank 1/5
            TdtStepPrediction(token: 30, probability: 0.6, duration: 0),      // step 1: resets consecutiveBlanks
            TdtStepPrediction(token: blankID, probability: 0.9, duration: 1), // step 2: blank 1/5
            TdtStepPrediction(token: blankID, probability: 0.9, duration: 1), // step 3: blank 2/5
            TdtStepPrediction(token: blankID, probability: 0.9, duration: 1), // step 4: blank 3/5
            TdtStepPrediction(token: blankID, probability: 0.9, duration: 1), // step 5: blank 4/5
            TdtStepPrediction(token: blankID, probability: 0.9, duration: 1), // step 6: blank 5/5 -> stops
            TdtStepPrediction(token: 99, probability: 1.0, duration: 1),      // must not be consumed
        ]

        var interiorStepper = ScriptedTdtStepper(predictions: scripted)
        let interior = try TdtDecodeLoop.decode(
            sequenceLength: 4,
            actualFrames: 4,
            frameCount: 4,
            blankID: blankID,
            isLastChunk: false,
            isCancelled: { false },
            stepper: &interiorStepper
        )

        var lastStepper = ScriptedTdtStepper(predictions: scripted)
        let lastChunk = try TdtDecodeLoop.decode(
            sequenceLength: 4,
            actualFrames: 4,
            frameCount: 4,
            blankID: blankID,
            isLastChunk: true,
            isCancelled: { false },
            stepper: &lastStepper
        )

        #expect(interior == [
            TdtEmission(id: 10, frame: 0, duration: 2, confidence: Double(Float(0.8))),
        ])
        #expect(interiorStepper.jointCalls == [
            JointCall(frame: 0, biasFrame: nil),
            JointCall(frame: 2, biasFrame: nil),
        ])
        #expect(interiorStepper.decoderTokens == [blankID, 10])

        #expect(lastChunk == [
            TdtEmission(id: 10, frame: 0, duration: 2, confidence: Double(Float(0.8))),
            TdtEmission(id: 30, frame: 3, duration: 0, confidence: Double(Float(0.6))),
        ])
        // Flush variations for effectiveLength=4, frameCount=4: [3, 3, 2].
        #expect(lastStepper.jointCalls == [
            JointCall(frame: 0, biasFrame: nil),
            JointCall(frame: 2, biasFrame: nil),
            JointCall(frame: 3, biasFrame: 3), // step 0 % 3 == 0
            JointCall(frame: 3, biasFrame: 3), // step 1 % 3 == 1
            JointCall(frame: 2, biasFrame: 3), // step 2 % 3 == 2
            JointCall(frame: 3, biasFrame: 3), // step 3 % 3 == 0
            JointCall(frame: 3, biasFrame: 3), // step 4 % 3 == 1
            JointCall(frame: 2, biasFrame: 3), // step 5 % 3 == 2
            JointCall(frame: 3, biasFrame: 3), // step 6 % 3 == 0
        ])
        #expect(lastStepper.decoderTokens == [blankID, 10, 30])
        #expect(lastStepper.emittedEvents == [
            EmittedEvent(token: 10, frame: 0),
            EmittedEvent(token: 30, frame: 3),
        ])
    }

    @Test func lastChunkFlushRespectsMaxSymbolsPerStep() throws {
        let scripted: [TdtStepPrediction] = [
            TdtStepPrediction(token: blankID, probability: 1.0, duration: 2), // frame 0 -> 2 (exits main loop)
        ] + (0..<(TdtDecodeLoop.maxSymbolsPerStep + 3)).map {
            TdtStepPrediction(token: 50 + $0, probability: 0.5, duration: 0)
        }
        var stepper = ScriptedTdtStepper(predictions: scripted)

        let emissions = try TdtDecodeLoop.decode(
            sequenceLength: 2,
            actualFrames: 2,
            frameCount: 2,
            blankID: blankID,
            isLastChunk: true,
            isCancelled: { false },
            stepper: &stepper
        )

        #expect(emissions.count == TdtDecodeLoop.maxSymbolsPerStep)
        #expect(emissions.map(\.id) == Array(50..<(50 + TdtDecodeLoop.maxSymbolsPerStep)))
        #expect(stepper.jointCalls.count == 1 + TdtDecodeLoop.maxSymbolsPerStep)
        #expect(stepper.decoderTokens == [blankID] + Array(50..<(50 + TdtDecodeLoop.maxSymbolsPerStep)))
    }
}
