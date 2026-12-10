//! 命令历史的纯逻辑（app 侧）：提示符门控、打码回显识别、配置监听的历史文件事件过滤。
//!
//! 采集引擎（laterterm-termview 的 `cmdline`）在用户回车时把屏幕回显与「提示符原文」
//! 交回来。引擎只保证两件事：取到的文本是「提示符末列起、到光标列与光标行回显末尾
//! 较大者」之间的回显；无回显的输入取到空文本、连缓冲区都不进。它分不清那一行是
//! 不是 shell 提示符——sudo / ssh /
//! python / heredoc 续行同样是「前缀 + 输入」的形态，所以由 [`prompt_is_capturable`]
//! 按提示符原文做启发式判定，任一规则命中即不入史。
//!
//! 这套门控是启发式的：没列出的 REPL、空提示符以外的 stdin 行仍可能入史；界面文案
//! 不得写成「密码不入史」这类绝对承诺。

use laterterm_config::history::HISTORY_FILE_NAME;
use regex::Regex;
use std::path::PathBuf;
use std::sync::LazyLock;

/// G3 续行提示符（归一化后精确匹配）。覆盖 bash / zsh 的 PS2 家族、python 的 `>>>`
/// 与 `...`、R 与 node 的 `> `。精确匹配是为了不误伤 fish 的 `user@host ~>` 这类
/// 主提示符。
const CONTINUATION_PROMPTS: &[&str] = &[
    ">",
    "->",
    ">>",
    ">>>",
    "...",
    "…",
    "continue>",
    "loop>",
    "repeat>",
    "select>",
    "cursh>",
    "dquote>",
    "quote>",
    "bquote>",
    "heredoc>",
    "nowdoc>",
    "cmdsub>",
    "cmdsubst>",
    "bckslsh>",
    "backtick>",
    "param>",
    "arith>",
    "if>",
    "then>",
    "else>",
    "for>",
    "foreach>",
    "while>",
    "case>",
    "coproc>",
    "function>",
    "autoload>",
    "mapfile>",
];

/// G4 已知程序提示符（归一化后精确匹配）。`(gdb)` / `(lldb)` 归一化后什么都不剩，
/// 实际落在 G1 补充上；留在表里与设计清单对齐。
const PROGRAM_PROMPTS: &[&str] = &[
    "mysql>",
    "sqlite>",
    "sqlite3>",
    "hive>",
    "spark-sql>",
    "cqlsh>",
    "ftp>",
    "sftp>",
    "(gdb)",
    "(lldb)",
];

/// G4 以其一开头并以 `>` 结尾的提示符（不分大小写：`MariaDB [(none)]>`）。
const PROGRAM_PROMPT_PREFIXES: &[&str] = &["mariadb", "postgres", "irb(", "pry(", "iex", "mongo"];

/// G4 `host:port>` 形态（redis-cli 的 `127.0.0.1:6379>`，可带 `[db]`）。
static HOST_PORT_PROMPT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\w[\w.\-]*:\d+(\[\d+\])?>$").expect("host:port 提示符正则合法"));

/// G5 归一化后的提示符以其结尾即丢弃（不分大小写）。
const SECRET_PROMPT_SUFFIXES: &[&str] = &[
    "password",
    "passwd",
    "token",
    "secret",
    "pin",
    "username",
    "user name",
    "login",
    "credential",
    "otp",
    "用户名",
    "账号",
    "帐号",
    "口令",
    "令牌",
    "验证码",
    "动态码",
];

/// G5 提示符包含即丢弃（不分大小写）。
const SECRET_PROMPT_NEEDLES: &[&str] = &[
    "passphrase",
    "passcode",
    "密码",
    "api key",
    "access key",
    "private key",
    "verification code",
];

/// G6 备用屏内允许的提示符终止符。
const ALT_SCREEN_TERMINATORS: &[char] =
    &['$', '#', '%', '❯', '›', '»', '❮', '➜', 'λ', '✗', '✓', '>'];

/// 程序隐藏回显时常见的打码字符。
const MASK_CHARS: &[char] = &['*', '●', '•', '·', '◦'];

/// 历史文件落盘时的临时文件名：[`laterterm_config::HistoryLog::save_to`] 把主文件扩展名
/// 换成 `jsonl.tmp`，默认路径下即此名。
pub(crate) const HISTORY_TMP_FILE_NAME: &str = "history.jsonl.tmp";

/// 这一行回车提交的输入是否可以入史：按提示符原文依次判定，任一命中即 `false`。
///
/// 1. **G1 空提示符**：光标在行首、前面什么都没有——`cat > file` 的正文、
///    `git credential approve` 的 `password=…`、`sort` / `bc` 的 stdin 行。
/// 2. **G2 以冒号结尾**：程序问答提示的通用形态（`Name:`、`请输入：`、
///    `AWS Secret Access Key [None]:`）。
/// 3. **G3 续行提示符**：heredoc / 循环 / 引号未闭合的续行，python 的 `>>>`。
/// 4. **G4 已知程序提示符**：mysql / sqlite / gdb / irb / redis-cli 等。
/// 5. **G5 敏感关键词**：password / token / 验证码 等结尾，或含 passphrase 等。
/// 6. **G6 仅备用屏内**：提示符必须以 shell 终止符（`$ # % ❯ …`）结尾，把 vim /
///    htop / less 这类全屏程序里的输入挡在外面；tmux 里的内层 shell 提示符只要以
///    这些符号结尾就能入史。
///
/// G3–G5 判定前先做[`归一化`](normalize_prompt)（去尾冒号与尾部默认值组），这样
/// `Password [None]:` 能匹配到 `password`；G2 因此必须在归一化之前判定，否则冒号
/// 已被剥掉、永远命不中。
pub(crate) fn prompt_is_capturable(prompt: &str, alt_screen: bool) -> bool {
    let trimmed = prompt.trim();
    // G1：空提示符。
    if trimmed.is_empty() {
        return false;
    }
    // G2：以冒号结尾。
    if trimmed.ends_with(':') || trimmed.ends_with('：') {
        return false;
    }
    let normalized = normalize_prompt(trimmed);
    // G1 补充：归一化后什么都不剩（提示符只是一个默认值组）同样视同空提示符。
    if normalized.is_empty()
        // G3：续行提示符。
        || is_continuation_prompt(normalized)
        // G4：已知程序提示符。
        || is_program_prompt(normalized)
        // G5：敏感关键词。
        || is_secret_prompt(normalized)
    {
        return false;
    }
    // G6：仅备用屏内要求以 shell 终止符结尾。
    if alt_screen && !has_shell_prompt_terminator(trimmed) {
        return false;
    }
    true
}

/// 归一化：去尾部冒号（半角 / 全角）→ 去尾部 `[...]` / `(...)` 形式的默认值组
/// （如 `[None]`），最多两轮。入参须已去除首尾空白；返回值同样无尾部空白。
fn normalize_prompt(trimmed: &str) -> &str {
    let mut text = trimmed;
    for _ in 0..2 {
        let before = text;
        text = text
            .strip_suffix('：')
            .or_else(|| text.strip_suffix(':'))
            .unwrap_or(text);
        text = strip_trailing_bracket_group(text).unwrap_or(text);
        text = text.trim_end();
        if text == before {
            break;
        }
    }
    text
}

/// 去掉尾部一层 `[...]` / `(...)`（组内非空且不再嵌套括号），返回其左侧部分。
fn strip_trailing_bracket_group(text: &str) -> Option<&str> {
    let open = match text.chars().next_back()? {
        ']' => '[',
        ')' => '(',
        _ => return None,
    };
    let open_index = text.rfind(open)?;
    let inner = &text[open_index + open.len_utf8()..text.len() - 1];
    if inner.is_empty() || inner.contains(['[', ']', '(', ')']) {
        return None;
    }
    Some(text[..open_index].trim_end())
}

/// G3：续行提示符。
fn is_continuation_prompt(normalized: &str) -> bool {
    CONTINUATION_PROMPTS.contains(&normalized)
}

/// G4：已知程序提示符——精确表、`前缀…>`、或 `host:port>` 形态。
fn is_program_prompt(normalized: &str) -> bool {
    if PROGRAM_PROMPTS.contains(&normalized) || HOST_PORT_PROMPT.is_match(normalized) {
        return true;
    }
    normalized.ends_with('>') && {
        let lowered = normalized.to_ascii_lowercase();
        PROGRAM_PROMPT_PREFIXES
            .iter()
            .any(|prefix| lowered.starts_with(prefix))
    }
}

/// G5：敏感关键词——以其结尾，或包含。
fn is_secret_prompt(normalized: &str) -> bool {
    let lowered = normalized.to_lowercase();
    SECRET_PROMPT_SUFFIXES
        .iter()
        .any(|suffix| lowered.ends_with(suffix))
        || SECRET_PROMPT_NEEDLES
            .iter()
            .any(|needle| lowered.contains(needle))
}

/// G6：去尾空白后最后一个字符属于 shell 提示符终止符集合。
fn has_shell_prompt_terminator(trimmed: &str) -> bool {
    trimmed
        .chars()
        .next_back()
        .is_some_and(|last| ALT_SCREEN_TERMINATORS.contains(&last))
}

/// 是否为隐藏回显的打码串：长度 ≥4 且全是同一个 `* ● • · ◦` 字符。
pub(crate) fn is_mask_echo(text: &str) -> bool {
    let Some(first) = text.chars().next() else {
        return false;
    };
    MASK_CHARS.contains(&first) && text.chars().count() >= 4 && text.chars().all(|ch| ch == first)
}

/// 配置监听事件是否只涉及历史文件（`history.jsonl` 及其 `.tmp`）。
///
/// macOS 不设 XDG 变量时状态目录与配置目录是同一个，历史文件因此落在被递归监听的
/// 目录里；每次落盘都会触发一次主线程重读设置与全部主题。监听回调据此忽略纯历史
/// 事件。用「全部命中」而不是「任一命中」：事件里混进别的路径（或 FSEvents 上报的
/// 目录级路径）时照旧重载，宁可多读一次也不漏掉真正的配置热加载。
pub(crate) fn is_history_file_event(paths: &[PathBuf]) -> bool {
    !paths.is_empty()
        && paths.iter().all(|path| {
            path.file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|name| name == HISTORY_FILE_NAME || name == HISTORY_TMP_FILE_NAME)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn capturable(prompt: &str) -> bool {
        prompt_is_capturable(prompt, false)
    }

    fn alt_capturable(prompt: &str) -> bool {
        prompt_is_capturable(prompt, true)
    }

    /// 续行与 REPL：heredoc / 循环续行、python、mysql、redis-cli 一律不入史。
    #[test]
    fn continuation_and_repl_prompts_are_dropped() {
        for prompt in [
            "> ",
            "heredoc> ",
            "for> ",
            "dquote>",
            "cmdsub> ",
            "while> ",
            ">>> ",
            "... ",
            "… ",
            "mysql> ",
            "sqlite> ",
            "hive>",
            "(gdb) ",
        ] {
            assert!(
                !capturable(prompt),
                "{prompt:?} 是程序/续行提示符，不得入史"
            );
        }
        // redis-cli 的 host:port> 形态（含可选 [db]）
        assert!(!capturable("127.0.0.1:6379> "));
        assert!(!capturable("127.0.0.1:6379[2]> "));
        // 备用屏内同样先过 G1–G5
        assert!(!alt_capturable("> "), "备用屏内的续行提示符仍被 G3 丢弃");
        assert!(!alt_capturable("mysql> "));
    }

    /// 问答类提示：冒号结尾（G2）与敏感关键词（G5）都不入史。
    #[test]
    fn question_and_secret_prompts_are_dropped() {
        for prompt in [
            "Name:",
            "请输入：",
            "请输入密码：",
            "AWS Secret Access Key [None]:",
            "Password:",
            "Enter passphrase for key '.ssh/id_rsa': ",
            "Verification code: ",
            "用户名：",
            "口令: ",
            "API Key: ",
        ] {
            assert!(!capturable(prompt), "{prompt:?} 是问答提示，不得入史");
        }
        // 归一化让 G5 匹配到冒号与默认值组之前的那个词
        for prompt in [
            "Password",
            "password [None]",
            "Enter passphrase",
            "Verification code",
            "api key",
            "OTP",
            "PIN",
            "Login",
            "验证码",
        ] {
            assert!(!capturable(prompt), "{prompt:?} 是敏感提示，不得入史");
        }
    }

    /// 空提示符（stdin 正文）不入史；常见 shell 提示符全部保留。
    #[test]
    fn empty_prompt_is_dropped_and_shell_prompts_are_kept() {
        assert!(!capturable(""), "空提示符 = 光标在行首");
        assert!(!capturable("   "), "纯空白提示符同空");
        assert!(!capturable("[None]"), "归一化后什么都不剩，视同空提示符");

        for prompt in [
            "$ ",
            "# ",
            "% ",
            "user@host:~/path$ ",
            "❯ ",
            "➜  dir ✗ ",
            "user@host ~> ",
            "host:dir> ",
            "(venv) user@host:~$ ",
            "user@host:~/projects/password-manager$ ",
            "➜  password-manager git:(main) ✗ ",
            "[12:00] user@host ~ ❯ ",
            "bash-5.2$ ",
            "user@host ~ [1]$ ",
            "myserver:~ # ",
        ] {
            assert!(capturable(prompt), "{prompt:?} 是 shell 提示符，必须保留");
        }
    }

    /// 已知程序提示符（G4）：精确表、`前缀…>`（不分大小写）。
    #[test]
    fn known_program_prompts_are_dropped() {
        for prompt in [
            "sqlite3> ",
            "spark-sql> ",
            "cqlsh> ",
            "ftp> ",
            "sftp> ",
            "(lldb) ",
            "MariaDB [(none)]> ",
            "irb(main):001:0>",
            "pry(main)>",
            "iex(1)>",
            "mongos> ",
        ] {
            assert!(!capturable(prompt), "{prompt:?} 是程序提示符，不得入史");
        }
        // `host:dir>` 不是 host:port：端口号必须是数字
        assert!(capturable("host:dir> "));
    }

    /// 备用屏：任意文本前缀被 G6 挡下，带 shell 终止符的照常入史。
    #[test]
    fn alt_screen_requires_a_shell_prompt_terminator() {
        for prompt in [
            "任意文本",
            "some text",
            "ls",
            "❯ ls",
            "user@host:~/path",
            "[12:00]",
        ] {
            assert!(
                !alt_capturable(prompt),
                "备用屏内 {prompt:?} 没有提示符终止符"
            );
        }
        for prompt in ["$ ", "❯ ", "➜  dir ✗ ", "user@host:~$ ", "λ "] {
            assert!(
                alt_capturable(prompt),
                "备用屏内 {prompt:?} 以终止符结尾，应入史"
            );
        }
        // G6 只管备用屏：主屏内同样的前缀放行（真实 shell 提示符形态千差万别，
        // 非集成场景下不做白名单）
        assert!(capturable("任意文本"));
    }

    /// 打码回显：≥4 个同一打码字符才算。
    #[test]
    fn mask_echo_is_detected() {
        for text in ["****", "●●●●", "••••", "····", "◦◦◦◦", "********"]
        {
            assert!(is_mask_echo(text), "{text:?} 是打码回显");
        }
        for text in [
            "",
            "*",
            "***",
            "* * * *",
            "••••x",
            "echo ****",
            "*•*•",
            "abcd",
        ] {
            assert!(!is_mask_echo(text), "{text:?} 不是打码回显");
        }
    }

    /// 历史文件事件：空数组 / 混合 / 其它文件不算，纯历史文件才算。
    #[test]
    fn history_file_event_detection() {
        let dir = Path::new("/cfg/laterterm");
        let event =
            |names: &[&str]| -> Vec<PathBuf> { names.iter().map(|name| dir.join(name)).collect() };
        assert!(!is_history_file_event(&[]), "空 paths 不算历史文件事件");
        assert!(is_history_file_event(&event(&["history.jsonl"])));
        assert!(is_history_file_event(&event(&["history.jsonl.tmp"])));
        assert!(
            is_history_file_event(&event(&["history.jsonl.tmp", "history.jsonl"])),
            "rename 的 from/to 两个路径都是历史文件"
        );
        assert!(
            !is_history_file_event(&event(&["history.jsonl", "settings.toml"])),
            "混进别的路径必须照旧重载"
        );
        assert!(!is_history_file_event(&event(&[
            "themes/a.toml",
            "session.json"
        ])));
        assert!(
            !is_history_file_event(&[dir.to_path_buf()]),
            "目录级路径不算"
        );
    }

    #[test]
    fn tmp_file_name_matches_what_save_to_writes() {
        assert_eq!(
            Path::new(HISTORY_FILE_NAME)
                .with_extension("jsonl.tmp")
                .file_name()
                .and_then(std::ffi::OsStr::to_str),
            Some(HISTORY_TMP_FILE_NAME)
        );
    }
}
