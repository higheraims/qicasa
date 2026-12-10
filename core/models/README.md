# Face models

Not committed (`*.onnx` is gitignored here); run `../../scripts/fetch-models.sh`
to download them. `faces/engine.rs` embeds both files with `include_bytes!` at
build time, so they must be present before `cargo build`.

| File | Source | Bytes | Licence |
|---|---|---|---|
| `face_detection_yunet_2023mar.onnx` | https://github.com/opencv/opencv_zoo/blob/main/models/face_detection_yunet/face_detection_yunet_2023mar.onnx | 232589 | MIT (`opencv_zoo/models/face_detection_yunet/LICENSE`) |
| `face_recognition_sface_2021dec.onnx` | https://github.com/opencv/opencv_zoo/blob/main/models/face_recognition_sface/face_recognition_sface_2021dec.onnx | 38696353 | Apache 2.0 (`opencv_zoo/models/face_recognition_sface/LICENSE`) |

Both licences are stated per-directory in the opencv_zoo repository and are
fine to ship under qicasa's GPLv3. Nothing here pulls in OpenCV
itself; only the `.onnx` files are used, run through `ort` (`faces/engine.rs`).
