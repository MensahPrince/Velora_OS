// How the linker makes msvcrt.dll.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    for argument in [
        "/entry:DllMain",
        "/base:0x7F7200000000",
        "/nodefaultlib",
        "/Brepro",
        // See ntdll's.
        "/alternatename:_fltused=__ImageBase",
    ] {
        println!("cargo:rustc-link-arg-cdylib={argument}");
    }
    // These come with Rust's own library, whose code calls them too.
    for name in ["memcpy", "memmove", "memset", "memcmp", "strlen"] {
        println!("cargo:rustc-link-arg-cdylib=/export:{name}");
    }
}
