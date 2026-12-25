//! The media source's code, read (it is built for Windows only): what Windows calls in it
//! goes through the guard.

/// Answers with a constant, nothing in it that can panic.
const PLAIN: [&str; 8] = [
    "KsProperty",
    "KsMethod",
    "KsEvent",
    "GetService",
    "LockServer",
    "SetD3DManager",
    "Pause",
    "DllCanUnloadNow",
];

#[test]
fn every_entry_point_is_guarded() {
    let text = include_str!("../src/lib.rs").replace("\r\n", "\n");
    // The COM methods (in the `NAME_Impl for` blocks), then the DLL's functions.
    let methods = text
        .split("\nimpl ")
        .skip(1)
        .filter(|b| b.lines().next().is_some_and(|l| l.contains("_Impl for ")))
        .filter_map(|b| b.split("\n}").next())
        .flat_map(|b| b.split("\n    fn ").skip(1));
    let functions = text
        .split("extern \"system\" fn ")
        .skip(1)
        .filter_map(|f| f.split("\n}").next());
    let mut seen = 0;
    for f in methods.chain(functions) {
        let name = f.split('(').next().unwrap_or_default();
        seen += 1;
        assert!(
            PLAIN.contains(&name) || f.contains("guarded(") || f.contains("guarded_code("),
            "{name} is not guarded"
        );
    }
    assert!(seen > 25, "only {seen} entry points found");
}
