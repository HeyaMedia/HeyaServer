# Third-party components in the container images

Heya Server has the [MIT license](LICENSE). This file lists what the images add beside the server and its Rust dependencies.

| Component | Version | Images | License |
| --- | --- | --- | --- |
| [jellyfin-ffmpeg](https://github.com/jellyfin/jellyfin-ffmpeg) | 8.1.3-2 | All | GPL version 3 |
| [ONNX Runtime](https://github.com/microsoft/onnxruntime), from [ort](https://ort.pyke.io) | 1.31.0 | All | MIT |
| [Dawn](https://dawn.googlesource.com/dawn) | With ONNX Runtime | Default, amd64 | BSD 3-Clause |
| [NVIDIA CUDA runtime, cuBLAS, cuRAND, NVRTC, nvJitLink and cuDNN](https://docs.nvidia.com/cuda/eula/) | CUDA 13, cuDNN 9.29 | `cuda` | NVIDIA software license agreements |
| [OpenVINO](https://github.com/openvinotoolkit/openvino) | 2026.4.1 | `openvino` | Apache 2.0 |
| [Intel compute runtime](https://github.com/intel/compute-runtime), [graphics compiler](https://github.com/intel/intel-graphics-compiler) and [GMM library](https://github.com/intel/gmmlib) | 26.44, 2.43.9, 22.10.2 | `openvino` | MIT |
| Debian packages | trixie | All | See `/usr/share/doc/*/copyright` |

jellyfin-ffmpeg runs as a separate program. Its source for this version is at the
[v8.1.3-2 tag](https://github.com/jellyfin/jellyfin-ffmpeg/tree/v8.1.3-2).

For Japanese lyrics in Latin letters, the server downloads the dictionary mecab-ipadic 2.7.0 in the form of [Lindera](https://github.com/lindera/lindera) 7.4.3.
It is not in the images. The Nara Institute of Science and Technology holds its copyright and gives it without any warranty.
Its [license and notice](https://github.com/lindera/lindera/blob/v7.4.3/lindera-ipadic/NOTICE.txt) lie beside it in the data directory as `NOTICE.txt`.

For search by description, the server uses [CLAP2 small](https://huggingface.co/laion/clap2-small-audioxl-s1B) by LAION,
at revision `c36ea6e8`, under the [Apache License 2.0](https://www.apache.org/licenses/LICENSE-2.0).
The two model files are changed from the original: they are converted to ONNX with half-precision weights.
[HeyaModels](https://github.com/HeyaMedia/HeyaModels) publishes them, with the script that converts them.
They are not in the images.

To find the beats of songs, the server uses the small model of [Beat This!](https://github.com/CPJKU/beat_this) by the Institute of Computational Perception, JKU Linz,
as ONNX files of [beat-this-rs](https://github.com/danigb/beat-this-rs) 1.1.0. Code and models are under the [MIT license](https://github.com/danigb/beat-this-rs/blob/v1.1.0/LICENSE).
Its authors add that some of the recordings it learned from are under copyright or limited Creative Commons licenses.
The files are not in the images.

The images carry the license files of the Debian, NVIDIA and OpenVINO packages.
The browser client has [its own list](https://github.com/HeyaMedia/HeyaClient/blob/main/LICENSES.md).
