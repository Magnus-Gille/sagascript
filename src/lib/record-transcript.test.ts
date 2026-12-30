import { describe, expect, it } from "vitest";
import { parseTranscriptLines } from "./record-transcript";

describe("parseTranscriptLines", () => {
  it("assigns distinct stable colour indices per speaker label", () => {
    const raw = [
      "System audio 1: Alltså jag tänker att det är",
      "System audio 1: Den som tror att det inte",
      "System audio 2: finns sådana produkter",
      "Microphone 2: Jag får fråga då",
      "System audio 1: supertydlig med att",
    ].join("\n");

    const parsed = parseTranscriptLines(raw);
    expect(parsed).toEqual([
      { speaker: "System audio 1", colorIndex: 0, text: "Alltså jag tänker att det är" },
      { speaker: "System audio 1", colorIndex: 0, text: "Den som tror att det inte" },
      { speaker: "System audio 2", colorIndex: 1, text: "finns sådana produkter" },
      { speaker: "Microphone 2", colorIndex: 2, text: "Jag får fråga då" },
      { speaker: "System audio 1", colorIndex: 0, text: "supertydlig med att" },
    ]);
  });

  it("keeps unlabelled plain transcripts intact without mislabelling colons in prose", () => {
    const raw = "Okay: fine\n\nNext paragraph here.";
    expect(parseTranscriptLines(raw)).toEqual([{ speaker: null, colorIndex: null, text: raw }]);
  });

  it("appends wrapped continuation lines to the current speaker turn", () => {
    const raw = "Me: First line\nsecond line\nOthers: Reply";
    expect(parseTranscriptLines(raw)).toEqual([
      { speaker: "Me", colorIndex: 0, text: "First line\nsecond line" },
      { speaker: "Others", colorIndex: 1, text: "Reply" },
    ]);
  });
});
