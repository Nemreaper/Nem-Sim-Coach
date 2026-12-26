fn main() {
    #[cfg(target_os = "windows")]
    {
        let mut res = winresource::WindowsResource::new();
        res.set("CompanyName", "Nemreaper");
        res.set("ProductName", "Nem Sim Coach");
        res.set("FileDescription", "Nem Sim Coach CLI");
        res.compile()
            .expect("failed to compile Windows version resource");
    }
}
