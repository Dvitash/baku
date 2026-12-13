# Cross-OS render validation

Two live runs on **14 December 2026 (CET)**. Linux (RTX 5090, OptiX) hosted the
`crossmetal` session. The Apple M4 Max (macOS 27.2.1, Metal) pulled work over
direct iroh QUIC, ALPN `baku/render/1`. Both operators explicitly selected
`mixed: true`; relay and mDNS were both disabled. No shared filesystem. Both
invocations returned `device: "MIXED"` and the mixed-preview warning. The
temporary trial grants were revoked on both machines.

## Containment checks

**Linux.** The workspace runner itself uses bubblewrap. On this host the
kernel denies another user namespace inside that runner. An independent
`bwrap --unshare-user` probe reproduced the denial. Under the outer sandbox
the integration test checks that the launcher refuses to produce a command
or output. Running the **same test executable directly on Linux** exercised
the positive branch: real contained Cycles CPU sequence and tile pixels
matched the home lane, and a scene with an external image was refused.
In both environments a bare `ba-daemon --render-child` was refused even with
a well-formed factory probe. The standard release build also passed all
12 real iroh loopback tests and `tools/farm-smoke.sh … --stress`: two 24/24
sequences (16 home and 4 on each of two workers), a 12-cell sheet, home
MP4/AAC, priority, one retry after SIGKILL, resume, cancel and revoke.

**Apple M4 Max.** The standard release binary and macOS user Keychain
completed pairing. On macOS 27.2.1 the kernel's effective Seatbelt
permissions were checked inside the child. In both CPU and Metal profiles
the test process could read the input, write its own output and could not
change the input, access a sibling directly or through relative/absolute
symlinks, link it, start another executable, bind TCP or connect to a
listening test endpoint. A real CPU sequence frame and sheet tile matched
home pixels. The native Metal reference and the cross-machine runs passed.
Revoke released the trial endpoints; the M4 had no remaining Baku processes.

The initial Metal probe exposed a crash in the system binary archive compiler
when its normal cache was outside the allowed tree. The verified profile
uses `CYCLES_METAL_DISABLE_BINARY_ARCHIVES=1` inside the child. It grants
neither the system-wide user cache nor file extensions to other processes.
An inherited control pipe fences parent loss. The warm process may move
from its local factory probe to one sealed input and one immutable recipe;
it retires at offer release, disconnect, cancellation or local pressure.

```sh
cargo +stable clippy --locked --workspace --all-targets --features farm -- -D warnings
cargo test --release --locked -p ba-farm --lib sandbox::macos::tests::seatbelt_denies
cargo test --release --locked -p ba-daemon --test farm_child
BAKU_GPU=1 cargo test --release --locked -p ba-daemon --test farm_child contained_metal_reference -- --ignored --exact
```

The Apple workspace lint used Rust 1.100.1. The device test needs a free
GPU; the ordinary suite leaves it ignored. The extended retained-process
test passed in **159.55 s** on the M4. It checked the 64×64 warm probe,
replaced the placeholder with a freshly sealed scene, validated two 128×72
frame receipts through the same pipe, then closed the parent end. The child
exited with the expected parent-loss status (125) within the 5 s deadline.
The native `ba-farm` library suite passed 92 tests. Its two ignored entries
are the child-only sentinel (run through the Seatbelt test) and a manual
login-Keychain write test.

## Post-rebase MCP comparison

The 0.6.1 changes include their own edits to the tool descriptions. To
isolate the worker feature's contribution, the Rust `tools/farm-idle.rs`
harness compared real `tools/list` replies from a fresh release build of
`origin/dev` at `6f66abc` against the default feature build at `c005643`.
Both responses were **49,566 bytes**, byte-for-byte identical (SHA-256
`eb99caf2b8c241810f5076527041f5815c32be0618d58fb11b861c37176154bc`).
That is zero new MCP tools and zero additional tool-list tokens. The
earlier measurements in [VALIDATION.md](VALIDATION.md) used a different base.

## Exact test setup

* Same source on both endpoints: `e2ec308a3edfaba036c49692ade88c81b0b56c5c`,
  based on `origin/dev` `6f66abc372071d192bc8875b97ec1c2caf73a1df` (the
  published `v0.6.1` tag, including #179 and #184). The native 0.6.0
  Blender 5.3 runtime on each machine
  reported the current shim patch SHA-256
  `76f0ff8cf1d04bea81b08253a872a53c88c5a5c76db5e0cf8a86b573130988df`.
  OCIO config SHA-256:
  `066a440ed1c02551fa3cacbb3af5d22d2efde7e4da5f2c14dffcca00c47751a0`.
* Clean release builds, Linux Rust 1.100.1 and Apple arm64 Rust 1.99.1.
  Separate private runtime, config, state, scratch and admission prefixes;
  `tasks=false`. The M4 had no running ba-daemon. The M5 had existing
  sessions, so it was left available to its owner.
* Home: `ba --session crossmetal worker host <worker-id>`. The signed,
  single-use, ID-bound line reached `ba worker join -` on the M4 via
  private stdin. No permanent service was installed for the test roots.
* The local author made a camera, animated blue cube and point light.
  Cycles GPU, 256 samples, adaptive sampling and denoising off, Standard
  view, 24 fps. One team GPU token held for Linux. The same logical
  document was rendered twice, each with **one** foreground command:

```sh
ba --session crossmetal render.sequence --json '{
  "frame_start":1,"frame_end":36,"frame_step":1,"chunk_size":1,
  "device":"GPU","width":1280,"height":720,"samples":256,
  "out_dir":"<private output for this pass>","detail":true
}'
```

## Measurements

| Pass | Selected path | Ready RTT | In-flight RTT | Verified | OptiX | Metal | Retries | Sent input | CAS hits | Return bytes | Command ms |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| cold | direct | 2,448 µs | 6,079 µs | 36/36 | 28 | 8 | 0 | 473,000 | 0 | 751,682 | 24,977.16 |
| warm | direct | 7,619 µs | 59,033 µs | 36/36 | 27 | 9 | 0 | 33,818 | 439,182 | 845,515 | 28,745.9 |

RTTs are the selected iroh path's live RTT estimates sampled at readiness and
during simultaneous leases. Both reported zero relay bytes. The warm pass
sent **92.85% less input**. CAS hit bytes are verified BLAKE3 leaves;
descriptor traffic is still charged as input. Command time excludes the
worker's readiness probe. The M4's separate contained factory-scene Metal
test took 265.19 seconds cold. The worker compiled without borrowing an
account-wide binary archive; a warm process served only one sealed offer.
Rearming between these jobs took roughly 167 seconds. These are correctness
and concurrency measurements, not a two-GPU throughput claim.

### Concurrency and parity

Every mixed job compared the same first frame on both backends before
accepting any production Metal lease. In each case the rounded-up mean
absolute sample difference was **0.001** and maximum **2** on the 0–255
scale (bounds 2 and 32). The comparison never counted as a public frame.
All 72 final PNGs independently matched their canonical journal SHA-256.
A separate RGBA8 decode across the two full sequences found 1,212 differing
samples out of 132,710,400; max 5, mean absolute error 0.000009720. A
transport checksum is not a promise of bitwise inter-device parity.

The home actor bracketed its local unit calls and the M4 child bracketed
native rendering through closed output. Times below are Unix microseconds.
Six concurrent clock observations bounded M4 minus Linux to
[-536703, +541504] µs at measurement time, allowing for the full machine-tool
round trips and 2 ms rounding margin. The overlaps below use the intersection
even at the extremes of that measured offset, assuming stable clocks.

| Pass | OptiX frame | OptiX interval | Metal frame | Metal interval | Conservative overlap |
|---|---:|---|---:|---|---:|
| cold | 26 | 1797205615304928–1797205615631626 | 24 | 1797205614393157–1797205616147873 | 301,441 µs |
| warm | 9 | 1797205794310699–1797205794799577 | 7 | 1797205793362447–1797205795352578 | 488,878 µs |

### Live `ba status` samples

The public IDs below are shortened. Only the active job is shown, with
per-frame provenance moved to the verification table.

**cold**

```json
{
  "farm": {
    "age_ms": 1015,
    "epoch": 3,
    "jobs": [
      {
        "cache_hit_bytes": 0,
        "calibration": [
          {
            "accepted": true,
            "device": "METAL",
            "frame": 1,
            "mae_milli": 1,
            "max": 2
          }
        ],
        "cycles": "OPTIX",
        "eta_s": 1,
        "home_frames": 26,
        "in_flight": 2,
        "input_bytes_sent": 473000,
        "job": null,
        "lanes": [
          {
            "id": "45a21ce406",
            "verified": 7
          }
        ],
        "output_bytes": 658982,
        "relay_bytes": 0,
        "retries": 0,
        "session": "crossmetal",
        "stage": "render",
        "total": 36,
        "verified": 33
      }
    ],
    "role": "home",
    "stale": false,
    "workers": [
      {
        "cycles": "OPTIX",
        "id": "home",
        "leased": [
          35
        ],
        "state": "rendering"
      },
      {
        "cache_hit_bytes": 0,
        "cycles": "METAL",
        "id": "45a21ce406",
        "input_bytes_sent": 473000,
        "leased": [
          33
        ],
        "path": "direct",
        "reason": null,
        "rtt_ms": 6,
        "rtt_us": 6079,
        "state": "rendering"
      }
    ]
  }
}
```

**warm**

```json
{
  "farm": {
    "age_ms": 1654,
    "epoch": 3,
    "jobs": [
      {
        "cache_hit_bytes": 439182,
        "calibration": [
          {
            "accepted": true,
            "device": "METAL",
            "frame": 1,
            "mae_milli": 1,
            "max": 2
          }
        ],
        "cycles": "OPTIX",
        "eta_s": 2,
        "home_frames": 26,
        "in_flight": 2,
        "input_bytes_sent": 33818,
        "job": null,
        "lanes": [
          {
            "id": "45a21ce406",
            "verified": 7
          }
        ],
        "output_bytes": 659330,
        "relay_bytes": 0,
        "retries": 0,
        "session": "crossmetal",
        "stage": "render",
        "total": 36,
        "verified": 33
      }
    ],
    "role": "home",
    "stale": false,
    "workers": [
      {
        "cycles": "OPTIX",
        "id": "home",
        "leased": [
          35
        ],
        "state": "rendering"
      },
      {
        "cache_hit_bytes": 439182,
        "cycles": "METAL",
        "id": "45a21ce406",
        "input_bytes_sent": 506818,
        "leased": [
          33
        ],
        "path": "direct",
        "reason": null,
        "rtt_ms": 59,
        "rtt_us": 59033,
        "state": "rendering"
      }
    ]
  }
}
```

### Published PNG SHA-256

| Frame | Cold backend | Cold SHA-256 | Warm backend | Warm SHA-256 |
|---:|---|---|---|---|
| 1 | OPTIX | `ef64d0a03affb103134bec0f04d2566ce6603b1d890921483bae7c0f3608ce91` | OPTIX | `26e14908fd1220b17dcaf6650e545e1d50dadd7553afdbd1a747fa3f9de9687f` |
| 2 | OPTIX | `10ce2a46449744cb413c9f898cd061244ec1a580342e22a520f221183cb805c9` | OPTIX | `abefcdeb46f068da735b61cba5e23ec883e447f054b45fe5e2286251891c68cd` |
| 3 | OPTIX | `a094869d1c7187615fefefd1787e2f45c721c8ef77c2e560c78d74d358577bff` | OPTIX | `432dc4c6038fb38403192b17181ed6e19b06d25419efee372f16e2207c1d3190` |
| 4 | OPTIX | `0dc4972d8dc24e4c181629501874b1e3e6bdb1de828bd27e873f193c7876dea5` | OPTIX | `d6777b3cb1dc92e7a0db45d09fbea6f2f70a8140be9926d2c25aaf790a55fdef` |
| 5 | OPTIX | `1b0787aa6c2a191e6cc60a076d0154faf36d059b15df13ec90d6c5795ef6902e` | OPTIX | `0d0bc9a05f1b491ed655f5b1329bafd41103bf6039dcb417777eeefe115b6b86` |
| 6 | METAL | `05e9d13124045460bf96b29ec5b7470b24068fc31fed863209ce7ff5243366a5` | OPTIX | `6e006f55fab656b583c9abb0614e52f5744af11a306d68086fb4e70ecbe7e67c` |
| 7 | OPTIX | `03fd7746ce90e0e2aeecdb30f280661456763e55f86170b4513b4051cbabf542` | METAL | `0e06978f4a495ca4408e80a9019c86a152f7e380d07be23c79740db1a69bfa0f` |
| 8 | OPTIX | `07ddc367f8ef87c6929f67cac54f2bfc60c4597f2f8de2003715793c43ca387b` | OPTIX | `72478d664dcaed734e3b4d36c8a55a200056a9ef80eccdd6a8fc1be92b0cb4b8` |
| 9 | METAL | `6aefb207bd49780c723ae282cdc0096b7cba3712b020fd35fb8bccf83a961b35` | OPTIX | `09437bd168030667f110181944fb2b8e399fc8d0dda81256f243a8ffff9f9b48` |
| 10 | OPTIX | `1ab33ad4548790fdae5a3ae23d40e015224d754215bfb0fbfe168854bd6d66ec` | OPTIX | `8fce996383202e31e95cef89b7d683c2e5c4e1017c547c2ad635726aa23f533a` |
| 11 | OPTIX | `27417d777438ba4b1ccec1c9ecf0dba960b9e1485fc73fa6867c5b1bbffc9543` | METAL | `f04bffa986e1e7ba712a363456c8d252f4223c573f97411cfac9553addd49de9` |
| 12 | METAL | `baad86ff9e74f96a063423bf01992859fdc95f9a1e1c48c1a1c297ba9cf45db1` | OPTIX | `8d978ee1dda74ad046a5a3a1620a7d89f79261e9fc0ec121f3080e0b8ca8fe0f` |
| 13 | OPTIX | `70d7d158e3fe45a0889b24346ac36ac558a45cf51ba1203617349a786ff44d72` | OPTIX | `76da04f93c6bf06f2b954bdf2b4a59a9f694b30c326fd32cb14cd87695cf9c63` |
| 14 | OPTIX | `6ccc79a09e4edeffbecfd7963d926f908c698be29c8f82d19bffee8de47bd3ed` | OPTIX | `23e124b3f1f67917e0df5f77f1ece30a4e96d8e1526070787b32c4c72795882a` |
| 15 | OPTIX | `6a4555feb74f15cadfd630736ab9a99fac3d0ddba4f29f341c75ce616a9d0041` | OPTIX | `e3d668213a54eab4506dc3a7ff3e9c75b9c9f8b7bc19a9c73e19838fe18c71e1` |
| 16 | METAL | `7e9029178ff51e7d86a6b3a85a70e46bd28c03bdee378bc1d85a84a0422fbe54` | METAL | `eda5a3c01222c4444a5dea69da28fe7cf8e8346b59e03e9399478bf27850be6a` |
| 17 | OPTIX | `38bcb1cfcb971019fc9fb079a2ed6a3eeb0f53f347afab0b2a62eec698d61d75` | OPTIX | `6ee2b56cdf778ad1902052b4d4b4732ad9743cd90ebf62a4cb24f44aff6b2799` |
| 18 | OPTIX | `b8971630cb006e24451c014b75d7fc7c05d20b9e1aed87d3fad12f38f427ea12` | OPTIX | `f4cc78df81857664882e5320cbb8e77dcdbf402440b3b20a987ef5ca2297470b` |
| 19 | OPTIX | `331ebcb7b574e9a0df9b653a964ebd063d448c7f699d05fbe917f8590e4c15fd` | OPTIX | `0a960109fae1795454e75c5be0e0bffefa0c126c1dc8837506346557c32ae05d` |
| 20 | METAL | `41015b4b8811dfc46fca81b6fc95b2e7a797e3541ed612a73a05e3b4d471bd93` | METAL | `bd7cc845a6bd45b914e1be196c4472ad2ec4dc5711ba57ff7d723f7929e64c46` |
| 21 | OPTIX | `a8878246957679aa62f71204ff41023f3601ef96ab341926c58e143c39731ae7` | OPTIX | `98b5682f0c49c38bcf7782781b2cebd1250bbdc6c066afc604536d60fdb07e3b` |
| 22 | OPTIX | `a1bb28bf1658f5d411022d19615b7539e4b960dd82778019da00004cc32e2fb3` | OPTIX | `828e20be737b0348fa1b4bfb14d7432b44753882a0111ca21ecc80dad70c97a7` |
| 23 | OPTIX | `8b4cd0c09193a456f292a32c7f2598aa04ec3ae854c87aa3e35d90be552cf7d5` | METAL | `8f6aa4688f7dc55ec3b87c700677a3af709bf562a1ccd0a00b5632e08fb290c9` |
| 24 | METAL | `b25356244d08c43947eadcf498c577ce66d5b1f38376b15d21a99c0734ebfc38` | OPTIX | `29469582cd877ca254693fd1258bdeef0ff9a4d4c50f8da11d900aaf279d9b8b` |
| 25 | OPTIX | `a19b0e97379f5050059d8a20e3bc3ed0312cc4a1eb468ad3839b9a9841c08f74` | OPTIX | `09138cbeaba9fb2136363934fb0336d39b54d472201d2ffe8ca79bd8dabb6f3e` |
| 26 | OPTIX | `899516368056ac5247bb739b252a2360677661bb7834989b924abc685a25840b` | METAL | `1b492b5de3d45ba5fdc9a5dc973d9c6e7b81e641206fc452aa899338a30a6c27` |
| 27 | OPTIX | `662474efc4cd85d3f134fe7c600e0eb425ae15e693edcccbcf3c0f5adbe8f961` | OPTIX | `8be79826dfab820f7078d4947aa2e0d6412cb515522b52cadf9c8b7268cbc877` |
| 28 | METAL | `aa989ce9d87f298ddb364654ae6419100a0122a58599dc6a0b625c91981d0df0` | OPTIX | `c3940b16251df9c3ac190711c0a826dc15cc2683dbbef3c9456fcdd4d143ba6a` |
| 29 | OPTIX | `dc1065f52fe8b44846e90acef45b88a451049967dd7c17173fd0b7d268ea039f` | METAL | `5114bf1b8ad671d48d6ead573faacb71a416c378708f184f57d74d58de29fa74` |
| 30 | OPTIX | `0a5176628fef17e9fe3405a00c8aba0b84fa10e85cb2efb63ea7f586fe50f6cf` | OPTIX | `78fdf357949bfb39d5b376b9b9d69f7c81a68fcc441879f193160e928a88c087` |
| 31 | OPTIX | `1c83fc53912c3791f394c03b1eee2983707ba4682483107e948da21d6b370917` | OPTIX | `aa789c265120460333bcd221ceadfa2db130a8b258268d9e91287708334992d5` |
| 32 | OPTIX | `d891054606f14bd4b8df106354e1390743f24694160d646b18239d1daeb8ad87` | OPTIX | `f3500df870c03a81d25b5125ffc55be20cc2fb28fd682f4213ca6f6ed45c3376` |
| 33 | METAL | `764d732bcf8774a3e6db898656cbfcbd67e7f3dec894f73516fa8dd095c5b172` | METAL | `aa6977c1748a25e3f054903122339a2fa0ee4b956f0ac6dc97f1bce91b4ace90` |
| 34 | OPTIX | `f303de4e3f2ae59f0b5baa03438a101182f44ce0c91fd84f781c4c33d06101ae` | OPTIX | `128376dc4352dab59a3242fa1c6b5abd5e8a8c601e728909ea1ab113386243a2` |
| 35 | OPTIX | `af7cc6c142a1d9c802da3abf8c3773adb199e7050c800983a942265f4a60a6d4` | OPTIX | `51d3f15aa8e38b5666b1a5aae215af46d871b75cccc9679c7689dcdebab9ce98` |
| 36 | OPTIX | `4a723c80f0495ac2ab77aa76e0b8f973ea23a111351744a642ae8ea54a74c17b` | METAL | `b001eccb785233ef1c8c9393726a28695cb09e80ed4d07c7ee78b67303a0138b` |
