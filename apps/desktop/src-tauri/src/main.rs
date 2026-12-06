// GUI app: never open a console window, in debug builds too.
#![windows_subsystem = "windows"]

fn main() {
    roachat_app::run()
}
