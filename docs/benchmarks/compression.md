# Lossless payload sizes

These measurements count bytes handed to RaptorQ, before framing and error
correction. The baseline is `develop` at `c8dc83f`. The receiver recovered
every input byte for byte.

| Input | Original (B) | Baseline (B) | Revised probe (B) | Probe and RLE (B) |
| --- | ---: | ---: | ---: | ---: |
| Repeated 32 KiB block | 196608 | 196608 | 162979 | 162979 |
| 320 × 320 grayscale PGM with two flat bands | 102415 | 102415 | 102415 | 99245 |

The first input has a short run of zeros in the first sample. The probe
now tries Brotli at quality 9, which finds the repeated block between
samples. In the second input, all three samples miss both bands. Encoding
each band as a single-symbol Brotli block saves 3170 bytes.

These cases exercise the two decisions in the encoder. In a separate
check of one PNG, JPEG, WebP, BMP, TXT, JSON and PDF each, all seven
payload sizes matched the baseline. Already compressed files can pass
through unchanged under the 2% rule in [§7.2](../../SPEC.md#72-compression).

## Reproduce the checks

The tests generate both inputs deterministically. The image test also
passes the frames through a simulated camera and compares the entire
received file, including the PGM header.

```sh
cargo test -p photon-core a_modest_probe_gain_can_hide_a_repeated_block
cargo test -p photon-core --test roundtrip a_grayscale_image_keeps_its_dimensions_and_pixels
```

To measure other files, pass their paths to the example. It checks the
recovered bytes before reporting the savings.

```sh
cargo run --release -p photon-core --example measure_compression -- photo.jpg notes.txt
```
