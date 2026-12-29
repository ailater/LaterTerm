//! 串口设备枚举与手填路径校验（docs/serial-design.md §7）。
//!
//! 返回本 crate 自有轻量结构 [`SerialDeviceInfo`]，不透出 serialport 类型
//! ——app 层不依赖 serialport（§7.1）。枚举的 `#[cfg]` 隔离收敛在
//! [`accepted_basename_prefixes`] 一个点；过滤/展示/校验逻辑全部是
//! cfg 无关纯函数，注入假端口列表即可无硬件单测（§9.1）。

use std::io;
use std::path::Path;

/// 一个可打开的串口设备。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SerialDeviceInfo {
    /// 打开用路径：Linux `/dev/ttyUSB0`；macOS `/dev/cu.*`（callin 设备，
    /// 无 DCD 握手等待——`/dev/tty.*` 遇对端不发 DCD 会卡 open，§7.1）。
    pub path: String,
    /// 下拉展示文案：设备名 + USB 元数据（厂商/产品/序列号），元数据缺失
    /// 降级为裸设备名（libudev 缺失发行版 / 非 USB 设备，§12 风险 5）。
    pub display: String,
}

/// 当前平台接受的设备基名前缀（平台差异的唯一隔离点，§7.1 Linux 优先）。
///
/// - Linux：收 `ttyUSB*`/`ttyACM*`（USB 转串口两大驱动族）；板载 `ttyS*`
///   默认不列——老式 DB9 罕见且误点必挂，需要时走手填路径兜底；
/// - macOS：收 `cu.*`（available_ports 会同时返回 cu./tty. 双节点，
///   crate 源码 posix/enumerate.rs IOCalloutDevice/IODialinDevice 实读）；
/// - 其余平台（非验收口径）：宽松全收，仅保证可编译。
pub(crate) fn accepted_basename_prefixes() -> &'static [&'static str] {
    #[cfg(target_os = "linux")]
    {
        &["ttyUSB", "ttyACM"]
    }
    #[cfg(target_os = "macos")]
    {
        &["cu."]
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        &["ttyUSB", "ttyACM", "cu."]
    }
}

/// 枚举串口设备：`serialport::available_ports()` + 平台过滤，路径排序保
/// 下拉顺序稳定。失败（IOKit/libudev 异常）如实上抛。
pub fn list_serial_devices() -> io::Result<Vec<SerialDeviceInfo>> {
    let ports = serialport::available_ports()
        .map_err(|error| io::Error::other(format!("枚举串口设备失败: {error}")))?;
    let mut devices = filter_devices_with(&ports, accepted_basename_prefixes());
    devices.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(devices)
}

/// 过滤纯函数（cfg 无关，§9.1）：从端口列表按基名前缀挑出本平台可打开
/// 的设备。前缀参数化——测试在同一平台上注入 Linux/macOS 两套口径。
pub(crate) fn filter_devices_with(
    ports: &[serialport::SerialPortInfo],
    prefixes: &[&str],
) -> Vec<SerialDeviceInfo> {
    ports
        .iter()
        .filter_map(|port| {
            let base = device_short_name(&port.port_name);
            let hit = prefixes.iter().any(|prefix| base.starts_with(prefix));
            hit.then(|| SerialDeviceInfo {
                path: port.port_name.clone(),
                display: display_name(&base, &port.port_type),
            })
        })
        .collect()
}

/// 展示文案：`设备名 — 厂商 产品（SN 序列号，USB vid:pid）`；非 USB 设备
/// 与元数据缺失逐段降级，永不因缺元数据而隐藏设备（§12 风险 5）。
fn display_name(base: &str, port_type: &serialport::SerialPortType) -> String {
    let serialport::SerialPortType::UsbPort(info) = port_type else {
        return base.to_string();
    };
    let mut parts: Vec<String> = Vec::new();
    let vendor_product = [info.manufacturer.as_deref(), info.product.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    if !vendor_product.is_empty() {
        parts.push(vendor_product);
    }
    if let Some(serial) = info.serial_number.as_deref().filter(|s| !s.is_empty()) {
        parts.push(format!("SN {serial}"));
    }
    parts.push(format!("{:04x}:{:04x}", info.vid, info.pid));
    format!("{base}（USB {}）", parts.join("，"))
}

/// 设备短名（路径末段）：会话标题与展示共用的口径。无文件名成分时
/// （空串/纯根），原样返回。
pub fn device_short_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

/// 手填设备路径校验（§7.1：绝对路径 + 非空 + 无控制字符；口径照
/// laterterm-local 的 shell 路径校验）。返回裁剪后的路径——路径不经
/// shell 解析，空格等常规字符合法，只挡真正不可打开的输入。
pub fn validate_manual_device_path(raw: &str) -> io::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "设备路径不能为空",
        ));
    }
    if !Path::new(trimmed).is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "设备路径必须是绝对路径（如 /dev/ttyUSB0）",
        ));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "设备路径不能包含控制字符",
        ));
    }
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serialport::SerialPortType;

    /// 构造假端口条目。
    fn port(name: &str, port_type: SerialPortType) -> serialport::SerialPortInfo {
        serialport::SerialPortInfo {
            port_name: name.to_string(),
            port_type,
        }
    }

    /// USB 端口类型快捷构造。
    fn usb(
        vid: u16,
        pid: u16,
        manufacturer: Option<&str>,
        product: Option<&str>,
        serial_number: Option<&str>,
    ) -> SerialPortType {
        SerialPortType::UsbPort(serialport::UsbPortInfo {
            vid,
            pid,
            serial_number: serial_number.map(Into::into),
            manufacturer: manufacturer.map(Into::into),
            product: product.map(Into::into),
        })
    }

    /// §9.1 行 7：枚举过滤纯函数——注入假端口列表（ttyUSB/ttyACM/ttyS/
    /// tty.usb/cu.usb），Linux 与 macOS 两套前缀口径在同一份 cfg 无关
    /// 测试里钉死。
    #[test]
    fn filter_keeps_only_platform_device_families() {
        let fake = vec![
            port(
                "/dev/ttyUSB0",
                usb(0x1a86, 0x7523, Some("QinHeng"), Some("CH340"), Some("0001")),
            ),
            port(
                "/dev/ttyACM0",
                usb(0x2341, 0x0043, Some("Arduino"), None, None),
            ),
            // 板载串口：Linux 不列（§7.1，误点必挂）
            port("/dev/ttyS0", SerialPortType::Unknown),
            port("/dev/ttyS3", SerialPortType::PciPort),
            // macOS dialin 节点：不列（open 遇对端不发 DCD 会卡）
            port(
                "/dev/tty.usbserial-1420",
                usb(0x0403, 0x6001, Some("FTDI"), Some("FT232"), None),
            ),
            // macOS callin 节点：列
            port("/dev/cu.usbserial-1420", SerialPortType::Unknown),
            // cu. 前缀命中即收（蓝牙串口等，v1 不做内容级白名单）
            port(
                "/dev/cu.Bluetooth-Incoming-Port",
                SerialPortType::BluetoothPort,
            ),
            port("/dev/cu.wchusbserial14230", SerialPortType::Unknown),
        ];

        let linux = filter_devices_with(&fake, &["ttyUSB", "ttyACM"]);
        let linux_paths: Vec<_> = linux.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(linux_paths, vec!["/dev/ttyUSB0", "/dev/ttyACM0"]);

        let macos = filter_devices_with(&fake, &["cu."]);
        let macos_paths: Vec<_> = macos.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(
            macos_paths,
            vec![
                "/dev/cu.usbserial-1420",
                "/dev/cu.Bluetooth-Incoming-Port",
                "/dev/cu.wchusbserial14230",
            ]
        );

        // 空前缀集合 = 全不收（防御口径）
        assert!(filter_devices_with(&fake, &[]).is_empty());
        // 纯函数保持输入顺序（排序是 list_serial_devices 的职责）
    }

    /// 展示文案：USB 元数据齐全时含厂商/产品/序列号/VID:PID；元数据缺失
    /// 与非 USB 设备降级为裸设备名。
    #[test]
    fn display_includes_usb_metadata_and_degrades_to_bare_name() {
        let full = display_name(
            "ttyUSB0",
            &usb(0x1a86, 0x7523, Some("QinHeng"), Some("CH340"), Some("0001")),
        );
        assert_eq!(full, "ttyUSB0（USB QinHeng CH340，SN 0001，1a86:7523）");

        let partial = display_name("ttyACM0", &usb(0x2341, 0x0043, None, None, None));
        assert_eq!(partial, "ttyACM0（USB 2341:0043）", "缺元数据只留 VID:PID");

        let non_usb = display_name(
            "/dev/cu.Bluetooth-Incoming-Port",
            &SerialPortType::BluetoothPort,
        );
        assert_eq!(
            non_usb, "/dev/cu.Bluetooth-Incoming-Port",
            "非 USB 设备降级为裸路径"
        );
    }

    /// §7.1 手填路径校验三条款：绝对路径、非空、无控制字符；trim 生效、
    /// 常规字符（点号/连字符）合法。
    #[test]
    fn manual_path_validation_enforces_three_clauses() {
        // 空与纯空白
        assert!(validate_manual_device_path("").is_err());
        assert!(validate_manual_device_path("   ").is_err());
        // 相对路径
        assert!(validate_manual_device_path("ttyUSB0").is_err());
        assert!(validate_manual_device_path("dev/ttyUSB0").is_err());
        // 控制字符（换行/NUL/ANSI ESC）
        assert!(validate_manual_device_path("/dev/tty\nUSB0").is_err());
        assert!(validate_manual_device_path("/dev/tty\u{0}USB").is_err());
        assert!(validate_manual_device_path("/dev/tty\u{1b}USB").is_err());

        // 合法：首尾空白裁剪、点号连字符保留
        assert_eq!(
            validate_manual_device_path("  /dev/ttyUSB0  ").unwrap(),
            "/dev/ttyUSB0"
        );
        assert_eq!(
            validate_manual_device_path("/dev/cu.usbserial-1420").unwrap(),
            "/dev/cu.usbserial-1420"
        );
    }

    /// 平台前缀面兜底：任何平台下前缀集合非空且成员非空（防 cfg 手滑把
    /// 某平台清成空集 = 枚举永远为空）。
    #[test]
    fn accepted_prefixes_non_empty_on_every_platform() {
        let prefixes = accepted_basename_prefixes();
        assert!(!prefixes.is_empty(), "前缀集合不得为空");
        assert!(prefixes.iter().all(|prefix| !prefix.is_empty()));
    }
}
