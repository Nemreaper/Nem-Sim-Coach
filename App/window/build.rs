fn main() {
    println!("cargo:rerun-if-changed=assets/AppIcon.ico");
    println!("cargo:rerun-if-changed=assets/icon_64.rgba");

    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/AppIcon.ico");
        res.set("CompanyName", "Nemreaper");
        res.set("ProductName", "Nem Sim Coach");
        res.set("FileDescription", "Nem Sim Coach");
        res.compile()
            .expect("failed to compile Windows icon resource");
    }
}
