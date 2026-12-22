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

The images carry the license files of the Debian, NVIDIA and OpenVINO packages.
The browser client has [its own list](https://github.com/HeyaMedia/HeyaClient/blob/main/LICENSES.md).
