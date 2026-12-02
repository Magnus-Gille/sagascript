# Model sources and integrity manifest

Sagascript downloads model artifacts only from immutable Hugging Face commit
revisions and verifies the exact git-LFS SHA-256 and byte size before any
artifact is renamed into the model directory. Existing artifacts are verified
again before they are handed to whisper.cpp or ONNX Runtime. CoreML ZIPs are
verified before `ditto` extracts them.

GGML and ONNX verification results are cached only in process memory and are
bound to the artifact's canonical path, expected digest, size, modification
time, device, inode, and change time. Consequently, each app or CLI process
performs one full SHA-256 pass before that artifact's first native parse; later
uses in the same process avoid repeating a multi-gigabyte hash. No persisted
hash-cache sidecar is trusted. CoreML directories contain an archive-provenance
marker written only after the pinned ZIP passes verification; an older
unmarked directory is quarantined before whisper.cpp can discover it and a
verified copy is backfilled.

This protects the model download supply chain and detects ordinary local file
corruption. It does not attempt to defend against a malicious account that can
modify both Sagascript's model directory and its running process.

The metadata below was read from the official Hugging Face model API with
`blobs=true` on 2026-07-10. `SHA-256` is the repository's git-LFS object ID,
not a checksum inferred from a filename or mutable branch.

## Whisper transcription models

| Source | Revision | License declared by repository |
|---|---|---|
| `ggerganov/whisper.cpp` | `5359861c739e955e79d9a303bcbc70fb988958b1` | MIT |
| `KBLab/kb-whisper-tiny` | `76d796af43a50fa34321efa562c9b9887a187463` | Apache-2.0 |
| `KBLab/kb-whisper-base` | `1499d2d2f0c7ed545bd6f2eec85287cf8d8c8b38` | Apache-2.0 |
| `KBLab/kb-whisper-small` | `3564d61a42fc210ceaa55a22a96dd64478959c78` | Apache-2.0 |
| `KBLab/kb-whisper-medium` | `0abe10b9d7f75d0902656e5c06c5c4d549604dc5` | Apache-2.0 |
| `KBLab/kb-whisper-large` | `d5d5984b4d8f7c4847a8ea203f1976285fb28300` | Apache-2.0 |
| `NbAiLab/nb-whisper-tiny` | `8b38492d0e4111d5d6ad825e979cb082a2da013a` | Apache-2.0 |
| `NbAiLab/nb-whisper-base` | `2ab372b6baa181a22f54f18030cae3703402c59e` | Apache-2.0 |
| `NbAiLab/nb-whisper-small` | `e9bb5cb83cb74c96239fd506163aa97cff2fce4c` | Apache-2.0 |
| `NbAiLab/nb-whisper-medium` | `0ed074d5985bd56ca4140159a9dbffbc3fb5117e` | Apache-2.0 |
| `NbAiLab/nb-whisper-large` | `8c6249fdeeb4dcd05e5735a4c39640607eb6e4ac` | Apache-2.0 |

| Artifact | Bytes | SHA-256 |
|---|---:|---|
| `ggml-tiny.en.bin` | 77,704,715 | `921e4cf8686fdd993dcd081a5da5b6c365bfde1162e72b08d75ac75289920b1f` |
| `ggml-tiny.bin` | 77,691,713 | `be07e048e1e599ad46341c8d2a135645097a538221678b7acdd1b1919c6e1b21` |
| `ggml-base.en.bin` | 147,964,211 | `a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002` |
| `ggml-base.bin` | 147,951,465 | `60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe` |
| `ggml-small.en.bin` | 487,614,201 | `c6138d6d58ecc8322097e0f987c32f1be8bb0a18532a3f88f734d1bbf9c41e5d` |
| `ggml-small.bin` | 487,601,967 | `1be3a9b2063867b937e64e2ec7483364a79917e157fa98c5d94b5c1fffea987b` |
| `ggml-medium.en.bin` | 1,533,774,781 | `cc37e93478338ec7700281a7ac30a10128929eb8f427dda2e865faa8f6da4356` |
| `ggml-medium.bin` | 1,533,763,059 | `6c14d5adee5f86394037b4e4e8b59f1673b6cee10e3cf0b11bbdbee79c156208` |
| `ggml-large-v3-turbo.bin` | 1,624,555,275 | `1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69` |
| `ggml-large-v3-turbo-q8_0.bin` | 874,188,075 | `317eb69c11673c9de1e1f0d459b253999804ec71ac4c23c17ecf5fbe24e259a1` |
| KB tiny `ggml-model-q5_0.bin` | 29,875,738 | `98d46b7d23e5528d006e8a42e29eb0cb39b44bed94e1329f10f57d1fd15c658b` |
| KB base `ggml-model-q5_0.bin` | 55,295,450 | `aead29b356bca8840e72a8dc2286e2d69e6702639751a1e60cb3c8eacefec546` |
| KB small `ggml-model-q5_0.bin` | 175,209,680 | `6768836a51abc902e420c613153e6d418c90ea2774e913274d02ab23170225b7` |
| KB medium `ggml-model-q5_0.bin` | 539,212,484 | `7f8762e0ade9e0073674c0d5acae942a0b1ea98add9baa008ee89c94eaba43d0` |
| KB large `ggml-model-q5_0.bin` | 1,081,140,203 | `6d2863812d7410322bb7d8647a5c7260761300fa946714c9ed66d22bb30bcb19` |
| NB tiny `ggml-model-q5_0.bin` | 29,875,738 | `e5fb42192cdf31bea624a524d035e8895030b2bb4b31d4ea2a1ebf0ea8f57237` |
| NB base `ggml-model-q5_0.bin` | 55,295,450 | `dcb9f3ab963cd288974c826c1519ff73b78b2372e80d388a6ce94f29c6a5b40f` |
| NB small `ggml-model-q5_0.bin` | 175,209,680 | `2a9025afb6e825fc4ae6a46671e0cb2f43e62f1dec87270deea6fe61b5285a20` |
| NB medium `ggml-model-q5_0.bin` | 539,212,484 | `18733de634af639a43b0f8c5f5a2ea0920de4c5b32a5570ec130981581c0e5e7` |
| NB large `ggml-model-q5_0.bin` | 1,081,140,203 | `feb5951ae694a62cfeb81fb501f6cfa8cc50d96bcddb1e4e8215f7006bac23a2` |

## Finnish model selection (2026-09-06)

Finnish (`fi`) recommends the existing **multilingual Whisper Base** model
(`base`, `ggml-base.bin`), not the English-only `base.en` model. Its pinned
artifact above is 147,951,465 bytes (about 148 MB). This is the original
multilingual model, not a Finnish fine-tune or a locally quantized derivative.
The optional Finnish-specialized Tiny model is described separately below;
it does not change the default automatically.

The [publisher's model repository](https://huggingface.co/ggerganov/whisper.cpp)
declares MIT; [OpenAI's Whisper license](https://github.com/openai/whisper/blob/main/LICENSE)
is MIT as well. The existing OpenAI Whisper attribution in
`THIRD_PARTY_NOTICES.md` covers this model family. Models remain separately
downloaded from the pinned publisher revision, not bundled in the installer.
Any future redistribution must retain the applicable copyright and permission
notice; adding Finnish is not a claim of publisher endorsement.

The owner selected Base for the initial Finnish integration instead of the
larger research candidate. The earlier Medium comparison does not establish
Base's Finnish accuracy or latency. Product-default decoding, spontaneous
native Finnish dictation and signed cold/warm latency remain acceptance checks;
no production-readiness or measured performance advantage is claimed here.
The existing matching Base CoreML encoder may be used on macOS through the
normal verified download path; backend support is not measured acceleration.

### Optional Finnish-specialized Tiny

`fi-whisper-tiny` downloads the publisher's existing GGML file unchanged; it is
not the retired Medium research candidate and is not a Sagascript-hosted model.
The exact artifact metadata was checked using the publisher's Hugging Face
tree API on 2026-09-06:

| Source | Revision | Artifact | Bytes | SHA-256 |
|---|---|---|---:|---|
| `Finnish-NLP/Finnish-finetuned-whisper-models-ggml-format` | `c58924b6deb4438756b3d38ecd67d65bdf20298d` | `ggml-model-fi-tiny.bin` | 77,691,730 | `41cf309b7f50523cfca724ae90924fcd0e4794205de57a66abc3cce627103ce8` |

The [pinned GGML publisher card](https://huggingface.co/Finnish-NLP/Finnish-finetuned-whisper-models-ggml-format/blob/c58924b6deb4438756b3d38ecd67d65bdf20298d/README.md)
declares Apache-2.0 and documents whisper.cpp usage. The same publisher's
[Finnish Tiny source card](https://huggingface.co/Finnish-NLP/whisper-tiny-finnish/blob/bc5193ed50c052c426230644d17a12c3a8f86df6/README.md)
declares Apache-2.0 and fine-tuning from OpenAI Whisper Tiny on Common Voice 11.
The GGML card does not identify the exact source checkpoint or conversion
command: do not claim a reproducible source-to-GGML derivation from these cards.
Neither pinned repository lists a separate LICENSE or NOTICE file. Preserve
Finnish-NLP attribution, the Apache-2.0 terms, and the underlying OpenAI Whisper
MIT attribution for any redistribution; this application downloads the
unmodified artifact directly from its publisher rather than bundling it.

This fine-tune is compatible only with explicit Finnish selection. There is
no verified matching CoreML encoder; using a generic Tiny encoder would change
its weights and is not supported. Generic Base remains recommended while the
specialist is evaluated against both Base and generic Tiny. Publisher metrics
are screening evidence, not proof of Sagascript dictation quality or latency.

The [2026-09-06 product-path screening](research/r4-finnish-screening-results.md)
found lower aggregate WER than both baselines and lower warm latency than Base,
but absolute error remained high. Base stays the default; the specialist remains
an optional evaluation choice pending separate native and application acceptance.

## Pianissimo models (Klang AI, CC BY 4.0)

Pianissimo is downloaded on demand, one model per language, from pinned Hugging
Face commits; the exact file lists, sizes and SHA-256 digests live in
`src-tauri/crates/sagascript-core/src/transcription/pianissimo_model.rs` and its
tests. Each artifact is verified file by file before it is installed.

| Model | Platform | Source | Revision | Download |
|---|---|---|---|---:|
| `pianissimo-sv` | macOS | `magnusgille/pianissimo-sv-coreml` (our Core ML conversion of `KlangAI/pianissimo-sv`, `scripts/pianissimo-coreml/`) | `6e33b64e174330a13bd61b9e40cfef7cfa2d28ce` | 637,642,054 B zip |
| `pianissimo-sv` | Windows on ARM | `KlangAI/pianissimo-sv-onnx` (int8) | `32118e6c01a88e3c4b4b735971195303a88d21ce` | 5 files |
| `pianissimo-da` | macOS | `KlangAI/pianissimo-da-coreml` (Klang AI's compiled 8-bit Core ML build, used unmodified) | `9e6213c13d3a91b87f8e4a2310ac77bec45e54ef` | 18 files, 631,355,155 B |
| `pianissimo-da` | Windows on ARM | `KlangAI/pianissimo-da-onnx` (int8) | `07f0f281017b06158012e463a60ee0e9b4817cab` | 5 files, 684,186,609 B |
| `pianissimo-no` | macOS | `KlangAI/pianissimo-no-coreml` (Klang AI's compiled 8-bit Core ML build, used unmodified; `Prompt.mlmodelc` and the fp16 folder are not downloaded) | `d93fe7c49d87ab03355507324a58118990a025a3` | 17 files, 639,851,007 B |
| `pianissimo-no` | Windows on ARM | `KlangAI/pianissimo-no-onnx` (int8; `prompt.onnx` is not downloaded) | `787efb7be7493f05df20fa8693772d68ce1f3304` | 5 files, 702,026,764 B |

The Norwegian checkpoint `KlangAI/pianissimo-no` (CC BY 4.0) serves Bokmål and
Nynorsk. Both exports have Bokmål (prompt 103) built into the encoder, so the
same four-model layout as Danish decodes Bokmål; Nynorsk (prompt 104) needs the
separate `Prompt` model after the encoder, which Sagascript does not run yet.
The SHA-256 digests were taken on 2026-12-02 (LFS digests from the Hub, small
files hashed after download) and match the publisher's `manifest.json` in the
ONNX repository. Setting `SAGASCRIPT_PIANISSIMO_NO_MODEL_DIR` to a full
`hf download` clone can pick up the `fp16/` encoder; point it at a folder with
only the files above.

The Danish checkpoint `KlangAI/pianissimo-da` (revision
`84b50304ce3c0eb4ca5e97c5ee1d6e6423c6e1a9`, `pianissimo-da.nemo` SHA-256
`6f1e05f618f3495c76fe27b5191471f6cf407d72043e5c7e05b6654a90d9ebd4`) was also
converted with our own pipeline (`convert.py --language da`). On 773 Danish
FLEURS test clips of at most 15 s, through the same engine host on the Neural
Engine of a MacBook Air M4, Klang AI's build scored 7.46 % WER in 35.8 s and our
conversion 7.56 % in 48.0 s (lowercase, punctuation removed). Sagascript
therefore downloads Klang AI's build and does not publish its own Danish
conversion. Klang AI's `parakeet_vocab.json` marks word starts with a space
instead of `▁`; the engine host normalizes that when it loads. Klang AI's ONNX
manifest names a checkpoint digest (`a5d9a301…`, 2,509,332,480 B) that differs
from the published `.nemo` file; we treat that as a repackaged archive and note
it here for provenance.

## VAD and diarization models

| Artifact/source | Revision | License | Bytes | SHA-256 |
|---|---|---|---:|---|
| `ggml-org/whisper-vad` / `ggml-silero-v5.1.2.bin` | `9ffd54a1e1ee413ddf265af9913beaf518d1639b` | MIT | 885,098 | `29940d98d42b91fbd05ce489f3ecf7c72f0a42f027e4875919a28fb4c04ea2cf` |
| `csukuangfj/sherpa-onnx-pyannote-segmentation-3-0` / `model.onnx` | `9403a6902bb58e3d5ae8c7e77c3422de279db2e0` | Mirror has no license field; its model card identifies `pyannote/segmentation-3.0` as the source, whose model card declares MIT | 5,992,913 | `220ad67ca923bef2fa91f2390c786097bf305bceb5e261d4af67b38e938e1079` |
| `Wespeaker/wespeaker-voxceleb-resnet34-LM` / `voxceleb_resnet34_LM.onnx` | `f0c48c298fd835726c27956a5d617bad7115627e` | CC-BY-4.0 | 26,530,309 | `7bb2f06e9df17cdf1ef14ee8a15ab08ed28e8d0ef5054ee135741560df2ec068` |

## CoreML encoder archives

All archives come from `ggerganov/whisper.cpp` revision
`5359861c739e955e79d9a303bcbc70fb988958b1` (MIT).

| Artifact | Bytes | SHA-256 |
|---|---:|---|
| `ggml-tiny.en-encoder.mlmodelc.zip` | 15,034,655 | `82b32eef73c94bb0c432a776a047b757d9525c26d84038a15d8798d7c8d1ee58` |
| `ggml-tiny-encoder.mlmodelc.zip` | 15,037,446 | `c88cbd2648e1f5415092bcf5256add463a0f19943e6938f46e8d4ffdebd47739` |
| `ggml-base.en-encoder.mlmodelc.zip` | 37,950,917 | `8cf860309e2449e2bdc8be834cf838ab2565747ecc8c0ef914ef5975115e192b` |
| `ggml-base-encoder.mlmodelc.zip` | 37,922,638 | `7e6ab77041942572f239b5b602f8aaa1c3ed29d73e3d8f20abea03a773541089` |
| `ggml-small.en-encoder.mlmodelc.zip` | 162,952,446 | `b2ef1c506378b825b4b4341979a93e1656b5d6c129f17114cfb8fb78aabc2f89` |
| `ggml-small-encoder.mlmodelc.zip` | 163,083,239 | `de43fb9fed471e95c19e60ae67575c2bf09e8fb607016da171b06ddad313988b` |
| `ggml-medium.en-encoder.mlmodelc.zip` | 566,993,085 | `cdc44fee3c62b5743913e3147ed75f4e8ecfb52dd7a0f0f7387094b406ff0ee6` |
| `ggml-medium-encoder.mlmodelc.zip` | 567,829,413 | `79b0b8d436d47d3f24dd3afc91f19447dd686a4f37521b2f6d9c30a642133fbd` |
| `ggml-large-v3-turbo-encoder.mlmodelc.zip` | 1,173,393,014 | `84bedfe895bd7b5de6e8e89a0803dfc5addf8c0c5bc4c937451716bf7cf7988a` |

The Q8 turbo GGML model intentionally reuses the same FP16 CoreML encoder as
the non-quantized turbo model.
