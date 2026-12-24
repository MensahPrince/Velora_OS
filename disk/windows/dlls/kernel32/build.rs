// How the linker makes kernel32.dll.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // It has nothing to do as it starts. `_fltused` is only a name that code
    // with floating point asks for, which Rust's core library has some of.
    for argument in ["/noentry", "/base:0x7F7100000000", "/nodefaultlib", "/Brepro", "/alternatename:_fltused=__ImageBase"] {
        println!("cargo:rustc-link-arg-cdylib={argument}");
    }
    // Functions that are ntdll.dll's, by another name. The loader goes
    // straight to those.
    for (name, real) in [
        ("HeapAlloc", "RtlAllocateHeap"),
        ("HeapFree", "RtlFreeHeap"),
        ("HeapReAlloc", "RtlReAllocateHeap"),
        ("HeapSize", "RtlSizeHeap"),
        ("HeapValidate", "RtlValidateHeap"),
        ("InitializeCriticalSection", "RtlInitializeCriticalSection"),
        ("EnterCriticalSection", "RtlEnterCriticalSection"),
        ("TryEnterCriticalSection", "RtlTryEnterCriticalSection"),
        ("LeaveCriticalSection", "RtlLeaveCriticalSection"),
        ("DeleteCriticalSection", "RtlDeleteCriticalSection"),
    ] {
        println!("cargo:rustc-link-arg-cdylib=/export:{name}=ntdll.{real}");
    }
}
