//! `idn-plugin-host`: CLAP and VST3 plugins in a process of their own, driven by the
//! mixing desk over standard input and output (`idn_plugin_host::main_with`).

fn main() -> std::process::ExitCode {
    idn_plugin_host::main()
}
