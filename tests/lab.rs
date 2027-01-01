//! A pretend internet with homes behind routers. See `lab.sh`.
#![cfg(target_os = "linux")]

fn lab(test: &str) {
    let o = std::process::Command::new("timeout")
        .args(["170", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/lab.sh")])
        .args([env!("CARGO_BIN_EXE_llmrc"), test])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&o.stdout);
    println!("{said}{}", String::from_utf8_lossy(&o.stderr));
    assert!(o.status.success() && said.contains("PASSED"), "{test}");
}

macro_rules! lab {
    ($($test:ident)*) => {$(
        #[test]
        #[ignore = "needs a system that lets normal users make their own network (unshare -Urnm)"]
        fn $test() {
            lab(stringify!($test));
        }
    )*};
}

lab!(introduce pass door first stuck move_ alone remove calm card cardpass);
