use std::{env, ffi::OsStr, process::Command};

fn main() {
    // Candle initializes a process-wide pool once, so probe each setting in
    // a fresh process. The calling thread participates alongside the workers.
    if env::args().nth(1).as_deref() == Some("--probe") {
        // SAFETY: this is a single-threaded executable without a test harness.
        unsafe { voxi_tiny_native::configure_candle_threads() };
        let threads = 1 + candle_core::utils::barrier_pool().n_workers();
        println!("{threads}");
        return;
    }

    // RAYON_NUM_THREADS=3 shows that unusable values do not fall through to
    // Rayon's setting or the core count.
    let cases: [(Option<&str>, &str); 7] = [
        (None, "1"),
        (Some(""), "1"),
        (Some("0"), "1"),
        (Some("-2"), "1"),
        (Some("two"), "1"),
        (Some(" 2"), "1"),
        (Some("2"), "2"),
    ];
    for (setting, expected) in cases {
        let mut probe = Command::new(env::current_exe().unwrap());
        probe.arg("--probe").env("RAYON_NUM_THREADS", "3");
        probe.env_remove("CANDLE_NUM_THREADS");
        if let Some(value) = setting {
            probe.env("CANDLE_NUM_THREADS", OsStr::new(value));
        }
        let output = probe.output().unwrap();
        assert!(output.status.success(), "{setting:?}: {output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            expected,
            "CANDLE_NUM_THREADS={setting:?}"
        );
    }
}
