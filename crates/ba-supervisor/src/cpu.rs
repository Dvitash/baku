//! Stable render inputs, not host names, processor indices, clock rates or load.
//! Include every core type on heterogeneous systems. Unknown hardware disables reuse.
use serde_json::{Value, json};

#[cfg(target_os = "linux")]
pub fn identity() -> Result<Value, String> {
    let text =
        std::fs::read_to_string("/proc/cpuinfo").map_err(|e| format!("read CPU identity: {e}"))?;
    linux(&text)
}

#[cfg(target_os = "linux")]
fn linux(text: &str) -> Result<Value, String> {
    let mut ids = std::collections::BTreeSet::new();
    for core in text.trim().split("\n\n") {
        let mut id = std::collections::BTreeMap::new();
        for (key, value) in core.lines().filter_map(|s| s.split_once(':')) {
            let key = key.trim();
            let value = value.trim();
            if matches!(
                key,
                "vendor_id"
                    | "cpu family"
                    | "model"
                    | "model name"
                    | "stepping"
                    | "microcode"
                    | "flags"
                    | "CPU implementer"
                    | "CPU architecture"
                    | "CPU variant"
                    | "CPU part"
                    | "CPU revision"
                    | "Features"
            ) && !value.is_empty()
            {
                id.insert(key, value);
            }
        }
        if id.is_empty() {
            continue;
        }
        if !(id.contains_key("model name") || id.contains_key("CPU part"))
            || !(id.contains_key("flags") || id.contains_key("Features"))
        {
            return Err("incomplete CPU model or ISA".into());
        }
        ids.insert(id);
    }
    if ids.is_empty() {
        return Err("unknown CPU model".into());
    }
    Ok(json!(ids))
}

#[cfg(all(not(target_os = "linux"), target_arch = "x86_64"))]
pub fn identity() -> Result<Value, String> {
    use std::arch::x86_64::{__cpuid, __cpuid_count};
    let vendor = __cpuid(0);
    let one = __cpuid(1);
    let seven = __cpuid_count(7, 0);
    let mut brand = Vec::new();
    if __cpuid(0x80000000).eax >= 0x80000004 {
        for i in 0x80000002..=0x80000004 {
            let r = __cpuid(i);
            brand.extend([r.eax, r.ebx, r.ecx, r.edx]);
        }
    }
    // Leaf 1 EBX contains the logical processor ID, so exclude it.
    Ok(
        json!({"vendor":[vendor.ebx,vendor.ecx,vendor.edx],"model":one.eax,"brand":brand,
        "isa":[one.ecx,one.edx,seven.ebx,seven.ecx,seven.edx],
        "avx2":std::is_x86_feature_detected!("avx2"),
        "avx512":std::is_x86_feature_detected!("avx512f")}),
    )
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn identity() -> Result<Value, String> {
    let mut model = [0u8; 256];
    let mut n = model.len();
    // SAFETY: NUL-terminated name, bounded output, no input/new value.
    if unsafe {
        libc::sysctlbyname(
            c"machdep.cpu.brand_string".as_ptr(),
            model.as_mut_ptr().cast(),
            &mut n,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || n <= 1
    {
        return Err("unknown Apple CPU model".into());
    }
    Ok(
        json!({"model":&model[..n], "neon":std::arch::is_aarch64_feature_detected!("neon"),
        "fp16":std::arch::is_aarch64_feature_detected!("fp16"),
        "dotprod":std::arch::is_aarch64_feature_detected!("dotprod")}),
    )
}

#[cfg(not(any(
    target_os = "linux",
    target_arch = "x86_64",
    all(target_os = "macos", target_arch = "aarch64")
)))]
pub fn identity() -> Result<Value, String> {
    Err("CPU identity unavailable on this platform".into())
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn model_and_isa_matter_but_frequency_and_cpu_number_do_not() {
    let first = "processor: 0\nmodel name: example\nflags: sse2\ncpu MHz: 2000";
    let other = "processor: 1\nmodel name: example\nflags: sse2\ncpu MHz: 900";
    assert_eq!(
        linux(first).unwrap(),
        linux(&format!("{first}\n\n{other}")).unwrap()
    );
    for changed in [
        first.replace("example", "different"),
        first.replace("sse2", "sse2 avx2"),
    ] {
        assert_ne!(linux(first).unwrap(), linux(&changed).unwrap());
    }
    assert!(linux("model name: example").is_err());
}
