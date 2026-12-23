//! 界面的各个面板，都是 `App` 的方法，每个文件一块区域。

mod connection;
mod controls;
mod elf_vars;
mod flash;
mod plot_panel;
mod radio;
mod watches;
mod wifi;

pub(crate) use elf_vars::{ElfLoaded, SavedWatch};
