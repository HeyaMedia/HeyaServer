"""Make the two CLAP2 model files that Heya Server loads, from LAION's original.

Usage: python export.py OUT [RECORDING ...]

OUT gets `audio.onnx` and `text.onnx` in half precision, which go into
`models/sonic/v1/clap2` of the data directory. With recordings, the script
compares the vectors of the new files with those of the original. It needs the
versions in `requirements.txt`, FFmpeg, and about 4 GB of memory.
"""

import hashlib
import subprocess
import sys
import urllib.request
from pathlib import Path

import numpy as np
import onnx
import onnxruntime as ort
import open_clip
import torch
from onnxruntime.transformers.float16 import convert_float_to_float16

MODEL = "laion/clap2-small-audioxl-s1B"
REVISION = "c36ea6e8f98edc0e2ae847c6cf534f72655337d0"
WEIGHTS = "5cf19eefa2d65686851b5f0ae81d22b5918ff6eb9479fa35f762669cca1eab5c"
FILES = (
    "open_clip_config.json",
    "open_clip_tiktoken/r50k_base.json",
    "open_clip_tiktoken/r50k_base.tiktoken",
    "processor_config.json",
    "tokenizer.json",
    "tokenizer_config.json",
    "open_clip_model.safetensors",
)
RATE = 32000
CLIP = RATE * 10
PATCHES = 504
WORDS = ["calm piano", "energetic drums", "a woman singing", "dark ambient drone"]


class Audio(torch.nn.Module):
    """A window of 10 s. Its grid never changes, so only the patches go in."""

    def __init__(self, model, coord, valid):
        super().__init__()
        self.model = model
        self.register_buffer("coord", coord)
        self.register_buffer("valid", valid)

    def forward(self, patches):
        inputs = {"patches": patches, "patch_coord": self.coord, "patch_valid": self.valid}
        return self.model.encode_audio(inputs, normalize=True)


class Words(torch.nn.Module):
    def __init__(self, model):
        super().__init__()
        self.model = model

    def forward(self, input_ids):
        return self.model.encode_text(input_ids, normalize=True)


def download(folder):
    for name in FILES:
        target = folder / name
        if not target.exists():
            target.parent.mkdir(parents=True, exist_ok=True)
            url = f"https://huggingface.co/{MODEL}/resolve/{REVISION}/{name}"
            request = urllib.request.Request(url, headers={"User-Agent": "heya-model-export/1.0"})
            with urllib.request.urlopen(request) as answer, open(target, "wb") as file:
                while block := answer.read(1 << 20):
                    file.write(block)
    found = hashlib.sha256((folder / "open_clip_model.safetensors").read_bytes()).hexdigest()
    if found != WEIGHTS:
        sys.exit(f"the weights have another checksum: {found}")


def clean(model):
    """Drop the notes of the exporter. They name folders of the machine."""

    def notes(entry):
        entry.doc_string = ""
        if hasattr(entry, "metadata_props"):
            del entry.metadata_props[:]

    def graph(part):
        for entry in [part, *part.node, *part.initializer, *part.value_info, *part.input, *part.output]:
            notes(entry)
        for node in part.node:
            for attribute in node.attribute:
                if attribute.HasField("g"):
                    graph(attribute.g)

    notes(model)
    graph(model.graph)
    for function in model.functions:
        notes(function)
        for entry in [*function.node, *function.value_info]:
            notes(entry)


def decode(path):
    command = ["ffmpeg", "-nostdin", "-v", "error", "-i", path, "-map", "0:a:0", "-vn",
               "-ac", "1", "-ar", str(RATE), "-t", "600", "-f", "f32le", "pipe:1"]
    return np.frombuffer(subprocess.run(command, capture_output=True, check=True).stdout, "<f4")


def windows(pcm):
    """Ten seconds around 20, 50 and 80 % of the recording, as the server takes them."""
    last = max(len(pcm) - CLIP, 0)
    for start in sorted({min(max(round(len(pcm) * at) - CLIP // 2, 0), last) for at in (0.2, 0.5, 0.8)}):
        yield np.resize(pcm[start:start + CLIP], CLIP)


def unit(vector):
    return vector / np.linalg.norm(vector)


def session(path):
    options = ort.SessionOptions()
    options.intra_op_num_threads = 4
    return ort.InferenceSession(str(path), options, providers=["CPUExecutionProvider"])


def main():
    out, recordings = Path(sys.argv[1]).resolve(), sys.argv[2:]
    source, full = out / "source", out / "full"
    full.mkdir(parents=True, exist_ok=True)
    download(source)
    torch.set_num_threads(4)
    torch.manual_seed(0)
    model, factory = open_clip.create_model_from_pretrained(f"local-dir:{source}")
    model.eval()
    prepare = factory()
    tokenizer = open_clip.get_tokenizer(f"local-dir:{source}")

    def patches(window):
        inputs = prepare((torch.from_numpy(window.copy())[None], RATE))
        assert inputs["patches"].shape[0] == PATCHES
        return inputs

    silence = patches(np.zeros(CLIP, dtype=np.float32))
    coord, valid = silence["patch_coord"][None], silence["patch_valid"][None]
    grid = (int(coord[..., 0].max()) + 1, int(coord[..., 1].max()) + 1)
    words = tokenizer(WORDS)
    with torch.inference_mode():
        originals = []
        for path in recordings:
            total = sum(model.encode_audio({k: v[None] for k, v in patches(w).items()}, normalize=True).numpy()[0]
                        for w in windows(decode(path)))
            originals.append(unit(total))
        word_originals = model.encode_text(words, normalize=True).numpy()
        # The exporter cannot follow a grid that depends on the input.
        import timm.models.naflexvit as naflex

        sizes = naflex.calculate_naflex_grid_sizes
        naflex.calculate_naflex_grid_sizes = lambda _: [grid]
        torch.onnx.export(Audio(model, coord, valid), (silence["patches"][None],), full / "audio.onnx",
                          dynamo=True, input_names=["patches"], output_names=["audio_embeds"])
        naflex.calculate_naflex_grid_sizes = sizes
        torch.onnx.export(Words(model), (words[:1],), full / "text.onnx",
                          dynamo=True, input_names=["input_ids"], output_names=["text_embeds"])
    del model

    for name in ("audio", "text"):
        half = convert_float_to_float16(onnx.load(full / f"{name}.onnx"), keep_io_types=True)
        clean(half)
        data = half.SerializeToString()
        assert str(Path.home()).encode() not in data and str(out).encode() not in data
        (out / f"{name}.onnx").write_bytes(data)
        print(f"{name}.onnx {len(data)} bytes, sha256 {hashlib.sha256(data).hexdigest()}")

    audio = session(out / "audio.onnx")
    cosines = []
    for path, original in zip(recordings, originals):
        total = sum(unit(audio.run(None, {"patches": patches(w)["patches"][None].numpy()})[0][0])
                    for w in windows(decode(path)))
        cosines.append(float(np.dot(unit(total), original)))
    if cosines:
        print(f"audio: {len(cosines)} recordings, lowest cosine {min(cosines):.6f}")
    text = session(out / "text.onnx")
    cosines = [float(np.dot(text.run(None, {"input_ids": words[i:i + 1].numpy()})[0][0], word_originals[i]))
               for i in range(len(WORDS))]
    print(f"text: {len(cosines)} prompts, lowest cosine {min(cosines):.6f}")


if __name__ == "__main__":
    main()
