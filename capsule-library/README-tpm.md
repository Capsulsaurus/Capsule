# TPM device signer — building & testing

`capsule_library::signers::tpm::TpmSigner` is the desktop (Linux / Windows) TPM 2.0 reference
`HardwareSigner`. It is behind the off-by-default `tpm` feature and **not** built in CI, because it
links the system `libtss2` and needs a real TPM (or a software TPM) to run.

## Build (a TPM-capable host: Linux or Windows)

```sh
# Debian/Ubuntu: the tss-esapi build needs the TSS2 headers + bindgen's clang.
sudo apt-get install -y libtss2-dev pkg-config clang
cargo build -p capsule-library --features tpm
```

On macOS there is no TPM; the reference is verified to compile + link on Linux. It returns the forms
`P256HybridSigningKey` composes into the device key: the `x‖y` public point and a DER-encoded
ECDSA-P256 signature.

## Smoke test with a software TPM (`swtpm`)

```sh
sudo apt-get install -y swtpm swtpm-tools tpm2-tools

# Start an emulated TPM listening on a socket.
mkdir -p /tmp/capsule-swtpm
swtpm socket --tpm2 --tpmstate dir=/tmp/capsule-swtpm \
  --ctrl type=tcp,port=2322 --server type=tcp,port=2321 --flags not-need-init &

# Point tss-esapi at it, then run the enroll → sign → verify round trip.
export TPM2TOOLS_TCTI="swtpm:host=127.0.0.1,port=2321"
cargo test -p capsule-library --features tpm signers::tpm
```

The test does nothing where `TPM2TOOLS_TCTI` is unset. CI does not run it.
