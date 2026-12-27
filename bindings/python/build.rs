fn main() {
    // 直接用 Cargo 构建 workspace 时，macOS 也由 Python 宿主解析扩展模块的符号。
    pyo3_build_config::add_extension_module_link_args();
}
