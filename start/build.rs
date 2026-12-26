//! Gives the program its icon in Windows, and the name that the task manager and the properties of the file show.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../assets/icon.ico");
    #[cfg(windows)]
    {
        let mut about = winresource::WindowsResource::new();
        about.set_icon("../assets/icon.ico");
        about.set("FileDescription", "Graph Dracula").set("ProductName", "Graph Dracula");
        about.compile().expect("the icon needs the Windows SDK");
    }
}
