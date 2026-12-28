# English punctuation pack (int8)

Fast insert-only punctuation and casing for English, consumed by
`sherpa-onnx` `OnlinePunctuation` (the Edge-Punct-Casing CNN-BiLSTM model).

## Files

| File | Role |
|---|---|
| `model.int8.onnx` | Int8 ONNX model (CNN-BiLSTM, punctuation + casing) |
| `bpe.vocab` | BPE vocabulary for the online punctuation model |
| `manifest.toml` | Acquisition record: upstream URL, license, expected files, SHA-256 |

The model binaries are **not committed to git**. They are fetched and
SHA-256-verified by the packaging tooling from the URL recorded in
`manifest.toml`.

## Acquisition

```bash
curl -L -o sherpa-onnx-online-punct-en-2024-08-06.tar.bz2 \
  https://github.com/k2-fsa/sherpa-onnx/releases/download/punctuation-models/sherpa-onnx-online-punct-en-2024-08-06.tar.bz2
# SHA-256: 9f5e5a72c7d2829635bd074fce92b6bbd5b78da8a52e7ad8ed1be933f366b99d
tar xjf sherpa-onnx-online-punct-en-2024-08-06.tar.bz2
cp sherpa-onnx-online-punct-en-2024-08-06/model.int8.onnx .
cp sherpa-onnx-online-punct-en-2024-08-06/bpe.vocab .
```

## Licensing

- Model weights: **Apache-2.0** (Edge-Punct-Casing, `frankyoujian/Edge-Punct-Casing`).
- `sherpa-onnx` runtime: **Apache-2.0**.

See `manifest.toml` for the pinned SHA-256 values of each file.

## Runtime behavior

- Loaded once at startup and kept warm; each call is a stateless, in-process
  inference pass. No network is used at load or inference (onnxruntime is
  statically linked).
- The model only inserts punctuation and restores casing; it never inserts,
  deletes, or reorders words.
