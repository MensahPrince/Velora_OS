// How the linker makes ntdll.dll.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    for argument in [
        // Where the kernel starts a process.
        "/entry:LdrInitializeThunk",
        // The place it's made for, which must always be free: nobody is there
        // to correct its addresses (see src/personality/windows/mod.rs).
        "/base:0x7F7000000000",
        "/nodefaultlib",
        "/Brepro",
        // A name that code with floating-point numbers asks for, only to show
        // that it has some. Any address will do.
        "/alternatename:_fltused=__ImageBase",
    ] {
        println!("cargo:rustc-link-arg-cdylib={argument}");
    }
}
