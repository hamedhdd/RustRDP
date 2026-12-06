fn main() {
    println!("cargo:rerun-if-changed=assets/RustRDP.ico");

    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/RustRDP.ico");
        res.set("ProductName", "RustRDP");
        res.set("FileDescription", "RustRDP — Remote Desktop Client");
        res.set("OriginalFilename", "RustRDP.exe");
        res.set("InternalName", "RustRDP");
        res.compile().expect("failed to compile Windows icon resource");
    }
}
