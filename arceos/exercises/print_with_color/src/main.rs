#![cfg_attr(feature = "axstd", no_std)]
#![cfg_attr(feature = "axstd", no_main)]

// 题目：让终端输出带颜色。
//
// 最省事的写法是直接在字符串里塞 ANSI 字面量（"\x1b[32m..."），但那样"颜色"和
// "内容"就绑死了，换主题要挨个改调用点。这里拆成两层：
//   1. `Sgr` —— 只表达语义（标题/成功/警告/错误），不含任何码值；
//   2. `paint` —— 由语义查 SGR 参数表，负责序列的开与闭。
// paint 用 core::fmt::Arguments + axstd::__print_impl 直接落到控制台，所以本应用
// 不需要分配器（不依赖 alloc::String），也不经过 log 等级过滤。
//
// ESC 写成 '\u{1B}' 而不是 C 风格 "\x1b"，避免在 Rust 源码里被误读成八进制转义。

#[cfg(feature = "axstd")]
use axstd::println;

/// 语义化的着色意图（不携带具体 ANSI 码）。
enum Sgr {
    Title,
    Success,
    Warn,
    Error,
}

impl Sgr {
    /// 语义 -> SGR 参数字符串。码值只在这张表里出现一次，方便统一调主题。
    const fn sgr(&self) -> &'static str {
        match self {
            // 加粗白用于标题，与 log level 无关
            Sgr::Title => "1;97",
            Sgr::Success => "92",
            Sgr::Warn => "93",
            Sgr::Error => "91",
        }
    }
}

const ESC: char = '\u{1B}';

/// 把 `text` 按 `style` 上色后直接打到控制台（无分配、无 log 等级过滤）。
///
/// 开色 / 内容 / 闭色必须拼成同一次打印，否则并发输出会串色；
/// 关闭用 SGR 0（`\e[m`），与 arceos `axlog::with_color!` 的写法保持一致。
fn paint(style: Sgr, text: &str) {
    #[cfg(feature = "axstd")]
    axstd::io::__print_impl(format_args!(
        "{ESC}[{}m{text}{ESC}[m\n",
        style.sgr(),
        text = text
    ));
    #[cfg(not(feature = "axstd"))]
    println!("{ESC}[{}m{text}{ESC}[m", style.sgr(), text = text);
}

#[cfg_attr(feature = "axstd", no_mangle)]
fn main() {
    paint(Sgr::Title, "[WithColor]: Hello, Arceos!");
    // 多打几行，验证映射表真的产出不同 SGR 参数，而不是碰巧只有一处色码。
    paint(Sgr::Success, "[WithColor]: green terminal output works");
    paint(Sgr::Warn, "[WithColor]: warn level hint");
    paint(Sgr::Error, "[WithColor]: error level hint");
}
