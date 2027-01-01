# ML worker

`ml-worker` pulls jobs from mdstore and processes one recipe at a time. Apple Silicon
supports transcription, denoising and level adjustment. Linux supports denoising
and level adjustment. mdstore handles indexing and search directly through LiteLLM.

| Recipe | Processing | Outputs |
| --- | --- | --- |
| `speech2md-v1` | Existing MOSS transcription/diarization and ReDimNet2 speaker reconciliation | Transcript Markdown and voiceprints |
| `audio-enhancement-dfn3-v1` | DeepFilterNet3 denoising and optional level adjustment | Enhanced audio per role and a capture manifest with provenance |
| `audio-levels-v1` | Level adjustment without denoising | Adjusted audio per role and a capture manifest with provenance |

The worker claims one job at a time from the locally available recipes.
Transcription loads MOSS and ReDimNet2 on demand; audio enhancement uses a
resident Rust DeepFilterNet helper. Both groups are evicted **five minutes after
their last job finishes**. A maintenance thread clears idle caches even while
another recipe is running, and never evicts a group in use. Level-only jobs do
not extend model lifetimes. DeepFilterNet resets stream state between tracks.

On lease loss, an active model call finishes and its result is discarded before
publication. Inputs are verified by SHA-256, outputs must match the assignment,
and mdstore fences stale attempts and validates atomic publication. The worker
removes its credential from the environment after creating the HTTP client.
Workspaces are isolated by server, job, and fingerprint. Starting a new fingerprint
removes that job's obsolete workspaces under its lock. The MOSS cache is shared
across a job’s fingerprints and validated by speech2md before reuse, so speaker
corrections can replay compatible generations. A file lock prevents two
attempts from concurrently using a job's workspace. Disposable enhancement
waveforms are cleaned up after completion or failure, and stale scratch is removed
before retrying. Failed attempts cannot publish old outputs left in the cache.

## Run

On Apple Silicon or Linux, with Nix and the same separate worker credential
configured on mdstore and in `MDSTORE_WORKER_TOKEN`:

```sh
nix run .#ml-worker -- --list-recipes
nix run .#ml-worker -- --server https://your-mdstore-host
# Claim at most one matching job, then exit:
nix run .#ml-worker -- --server https://your-mdstore-host --once \
  --recipes audio-enhancement-dfn3-v1
```

When no jobs are available, the worker polls once a second; failed requests
retry after ten seconds.

`--cache` defaults to `~/.cache/ml-worker`.
DeepFilterNet uses a resident native Rust/CPU runtime. Nix packages the
dependencies and embeds the DeepFilterNet3 model.

Use `--recipes speech2md-v1` for a transcription-only worker.
Use `ml-worker` for the additional recipes; its transcription recipe uses the
existing speech2md pipeline in the worker’s locked Python environment and retains
leased speaker-reference matching.

## Declare jobs

As with [transcription](../mdstore/README.md#assets-and-derived-documents),
add declarations under `derivations` in `config.yaml`. Recipe parameters live in
the authored source document's `ml` frontmatter mapping. Select `fields: [ml]` so
mdstore fingerprints those parameters and sends them in the assignment's frozen
`parameters` projection. All paths below are repository-relative, except files
inside the generated capture manifest, which are relative to that manifest.

### Audio enhancement for playback and model input

An example source document, `jobs/audio.md`:

```yaml
---
ml:
  denoise: true
  levels: true
  attenuation_db: 18
  tracks:
    - input: meetings/capture.mka
      stream_index: 0
      role: microphone
      output: meetings/microphone.enhanced.m4a
    - input: meetings/capture.mka
      stream_index: 1
      role: participants
      output: meetings/participants.enhanced.m4a
---
# Enhance a Meeting Capture recording
```

Its job declaration:

```yaml
derivations:
  enhance-meeting:
    source: jobs/audio.md
    recipe: audio-enhancement-dfn3-v1
    fields: [ml]
    inputs: [meetings/capture.mka]
    outputs:
      - meetings/microphone.enhanced.m4a
      - meetings/participants.enhanced.m4a
      - meetings/enhanced-capture.json
```

Upload the input through mdstore's normal file API before configuring the job.
Stream indices refer to audio streams in the file; Meeting Capture v2 manifests
identify the microphone and participant streams. Each role must be unique.
The output set must contain exactly the per-track files and one JSON manifest.
For level adjustment alone, select `audio-levels-v1` and omit `denoise` or set it
to `false`. For denoising alone, use `audio-enhancement-dfn3-v1` with `levels: false`.
At least one stage must be enabled. `attenuation_db` limits suppression to 0–36 dB.

The worker decodes each stream to 48 kHz PCM, denoises before level adjustment,
and compensates DeepFilterNet's processing delay. Padding protects the final
speech; it is trimmed after inference to retain the original sample count.
Microphone and participant roles remain separate, without silence removal,
VAD gating, source separation, or time compression.

Level adjustment measures track RMS and sample peaks, targets -23 dBFS RMS,
caps amplification at 12 dB, and leaves 1 dB of sample-peak headroom. Silent or
near-silent tracks below -60 dBFS RMS are not amplified. This is bounded constant
gain, not dynamic compression or a guarantee of perceived loudness. The manifest
records measured levels, applied gain, source hashes, parameters, and model version.

`.wav` and `.flac` outputs are lossless. `.m4a` uses AAC at 128 kb/s for convenient
browser playback and smaller transfers; it adds an encoding generation. Keep
originals unchanged. mdstore currently limits each worker output to 64 MiB;
choose an appropriate duration/format or split long recordings into jobs.

The generated manifest follows the existing Meeting Capture v1 per-file track
contract. A separate recording document can reference it with
`manifest: enhanced-capture.json`; assign the manifest and **all its audio files**
as inputs to its `speech2md-v1` job. This makes enhancement available as model
preprocessing without changing the original recording. Choose original or enhanced
inputs explicitly and compare transcript and speaker-match quality. MOSS and
ReDimNet2 do not require external denoising in their documented inference paths.

Enhanced files can be opened with the existing WebUI file player; an integrated
Original/Enhanced selector is not implemented.
The enhancement stage does not recover Zoom/Meet's original encoded packets or
apply decoder-side codec restoration to those packets.

## Development and remaining work

```sh
nix develop .#ml-worker
PYTHONPATH=ml-worker/src python -m pytest ml-worker/tests
uv sync --project ml-worker --extra dev
PYTHONPATH=ml-worker/src uv run --project ml-worker pytest ml-worker/tests
nix build .#checks.x86_64-linux.ml-worker
```

Fixture checks exercise real HTTP transfers, recipe execution, checksum
failure, lease loss, publication, gain control, and DeepFilterNet audio alignment.
Assessing transcription quality requires representative Zoom or Meet recordings
with reviewed transcripts and speaker identities.
OCR integration, codec restoration, launchd deployment, and the WebUI enhancement
selector remain separate work.
