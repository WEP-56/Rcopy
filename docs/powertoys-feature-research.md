# PowerToys 功能调研

调研时间：2026-07-03  
调研对象：Microsoft PowerToys 官方 GitHub 仓库与 Microsoft Learn 文档  
版本基线：GitHub 最新 release 为 `v0.100.2`，发布时间 2026-06-26。

## 结论摘要

PowerToys 是一个面向 Windows 高级用户的系统增强工具集合。它的核心特点不是单个功能极重，而是把大量低摩擦的小工具放到统一设置、统一更新、统一托盘和统一快捷键体系里。

对 RCopy 最有参考价值的是这几类：

- 剪贴板与粘贴增强：Advanced Paste、Command Palette 的剪贴板入口。
- 屏幕取样与识别：Color Picker、Text Extractor、Screen Ruler。
- 窗口与显示控制：Always On Top、Awake、Crop And Lock、Grab And Move、PowerDisplay、Light Switch。
- 快捷键与可发现性：Shortcut Guide、Command Palette、PowerToys Run。

RCopy 当前已经覆盖了 PowerToys 里的几条高频路径：`Win + V` 剪贴板历史、`Win + Shift + T` 截图 OCR、`Win + Shift + C` 吸色器、`Win + Ctrl + T` 窗口置顶、托盘保持唤醒。下一步如果继续对标，优先补齐“配置粒度、历史记录、可视反馈、排除规则、定时模式”这些体验细节，比直接扩张到所有 PowerToys 功能更实际。

## 当前功能清单

| 分类 | 功能 | 主要能力 | 默认入口 / 典型入口 | 对 RCopy 的启发 |
| --- | --- | --- | --- | --- |
| 剪贴板 | Advanced Paste | 将剪贴板内容转换为纯文本、Markdown、JSON、`.txt`、`.html`、`.png`；支持图片转文字、媒体转码；可选 AI 粘贴动作。 | `Win + Shift + V` | RCopy 可以先做本地版：纯文本粘贴、图片 OCR 粘贴、粘贴为文件。AI 动作可后置。 |
| 窗口 | Always On Top | 将当前窗口置顶，可显示边框、播放声音、配置排除应用、游戏模式禁用。 | `Win + Ctrl + T` | RCopy 已有置顶核心能力，缺少边框反馈、排除列表和 Game Mode 保护。 |
| 电源 | Awake | 临时阻止睡眠，不改系统电源计划；支持无限期、定时、到期时间、保持屏幕、托盘状态与 CLI。 | 设置页 / 托盘 | RCopy 已有开关型保持唤醒，建议补定时与“保持屏幕”开关。 |
| 取色 | Color Picker | 全屏取色、放大镜、颜色历史、颜色编辑器、格式自定义、鼠标按钮动作配置。 | `Win + Shift + C` | RCopy 已有取色核心能力，建议补颜色历史、多格式列表、滚轮缩放和编辑器。 |
| 命令行 | Command Not Found | PowerShell 7 命令不存在时提示可用 WinGet 包。 | PowerShell 模块 | 与 RCopy 当前方向弱相关。 |
| 启动器 | Command Palette | 统一命令面板：启动应用、运行命令、搜文件、搜网页、计算、开设置、WinGet、窗口切换、剪贴板历史、服务管理、注册表、RDP、性能监控、PowerToys 模块入口、扩展市场和 Dock。 | `Win + Alt + Space` | 可作为 RCopy 未来“统一入口”的长期参考，但短期实现成本高。 |
| 窗口 | Crop And Lock | 从现有窗口裁剪出缩略窗口、重挂载窗口或静态截图窗口。 | `Win + Ctrl + Shift + T/R` 等 | 可借鉴“冻结截图窗口”模式，和 OCR/取色的截图管线有复用空间。 |
| 系统配置 | Environment Variables | 用 GUI 管理用户/系统环境变量，支持配置文件分组。 | 设置页 | 低相关，偏系统管理工具。 |
| 窗口布局 | FancyZones | 自定义窗口布局和快速吸附。 | 拖动窗口 + 快捷键 | 工程量较大，和 RCopy 当前小工具定位不完全重合。 |
| 文件管理 | File Explorer add-ons | 为 File Explorer 增加预览窗格与缩略图支持。 | Explorer 预览窗格 | 需要 Shell 扩展/预览处理器，短期不建议碰。 |
| 文件管理 | File Locksmith | 从右键菜单查看文件被哪些进程占用。 | Explorer 右键菜单 | 可做成独立小工具，但需要进程句柄/文件锁枚举。 |
| 窗口 | Grab And Move | 按住 `Alt` 或 `Win` 后在窗口任意位置拖动移动窗口，右键拖动 resize。 | `Alt` + 鼠标拖动 | 可作为窗口增强 P1，需低级鼠标钩子和兼容性白名单。 |
| 网络配置 | Hosts File Editor | GUI 编辑 Windows hosts 文件。 | 设置页 | 低相关；需要管理员权限处理。 |
| 图片 | Image Resizer | Explorer 右键批量调整图片尺寸。 | Explorer 右键菜单 | 偏文件工具，不是 RCopy 当前主线。 |
| 输入 | Keyboard Manager | 键位重映射和快捷键重映射。 | 设置页 | 需全局键盘钩子/驱动级兼容考虑，风险较高。 |
| 主题 | Light Switch | 按日出日落、固定时间或夜间模式切换 Windows 亮/暗主题；可联动 PowerDisplay。 | 设置页 / 快捷键 | 可做成轻量模块，但和现有功能关联一般。 |
| 鼠标 | Mouse Utilities | Find My Mouse、Mouse Highlighter、Mouse Jump、Crosshairs、CursorWrap 等鼠标辅助。 | 多个快捷键/鼠标动作 | Find My Mouse、Highlighter 与 RCopy 的 overlay 技术栈契合，适合中期扩展。 |
| 多机控制 | Mouse Without Borders | 一套键鼠跨多台电脑控制，支持剪贴板/文件拖拽。 | 设置页 | 网络、多设备、安全模型复杂，不建议作为近期目标。 |
| 文件模板 | New+ | 在 Explorer 中从自定义模板创建文件/文件夹。 | Explorer 新建菜单 | 偏 Shell 集成。 |
| 文件预览 | Peek | 快速预览文件内容，不打断当前工作流。 | Explorer 快捷键 | 偏文件工具，需要格式预览体系。 |
| 显示 | PowerDisplay | 用 DDC/CI 控制外接显示器亮度、对比度、音量、输入源、旋转、色温、电源状态，并支持配置文件。 | 快捷键 / 托盘 | 功能有价值，但 DDC/CI 兼容性和设备差异会拉高维护成本。 |
| 文件管理 | PowerRename | 批量重命名，支持搜索替换、正则和撤销。 | Explorer 右键菜单 | 偏文件工具。 |
| 启动器 | PowerToys Run | 快速启动器，支持插件。 | `Alt + Space` | Command Palette 已经更像新方向；Run 可作为轻量启动器参考。 |
| 输入 | Quick Accent | 为没有相应键盘布局的用户快速输入带重音字符。 | 长按字母 / 快捷键 | 中文环境低相关。 |
| 注册表 | Registry Preview | 可视化和编辑 `.reg` 文件。 | 文件打开 / 设置页 | 偏系统管理，风险较高。 |
| 测量 | Screen Ruler | 基于边缘检测测量屏幕像素，支持边界、间距、水平、垂直模式。 | `Win + Ctrl + Shift + M` | 与截图 overlay 高度复用，适合做成 RCopy 的下一批轻量工具。 |
| 快捷键 | Shortcut Guide | 显示当前桌面状态下可用的 Windows 快捷键。 | `Win + Shift + /` 等 | 可提升工具可发现性，也可做 RCopy 内置快捷键面板。 |
| OCR | Text Extractor | 框选屏幕区域 OCR，结果复制到剪贴板；支持首选语言。 | `Win + Shift + T` | RCopy 已实现核心；可补首选语言、框选移动、语言包诊断。 |
| 工作区 | Workspaces | 一键启动一组应用并恢复到指定位置。 | 设置页 / 快捷方式 | 可借鉴状态捕获和窗口定位，但不是当前优先级。 |
| 演示 | ZoomIt | 屏幕放大、标注、录制，面向技术演示。 | 快捷键 | 可借鉴 overlay 绘制和注释工具；录制不建议短期做。 |

## 与 RCopy 已有功能的差距

### 剪贴板

RCopy 已有文本/图片历史、搜索、固定、删除、自动粘贴，且直接接管 `Win + V`。PowerToys 的 Advanced Paste 更偏“粘贴动作平台”：格式转换、粘贴为文件、图片 OCR、媒体转码和可选 AI。这里建议 RCopy 不急着做 AI，先补三个本地动作：

- `Ctrl + Shift + V` 或自定义快捷键：直接粘贴纯文本。
- 从当前剪贴板图片执行 OCR 并粘贴文字。
- 将当前剪贴板文本/图片粘贴为临时文件。

### 取色器

RCopy 目前是快速取像素并复制 HEX/RGB。PowerToys Color Picker 的完整体验包括：

- 颜色历史。
- 颜色编辑器，可微调 HSV/RGB/HEX。
- 多格式可见性配置。
- 鼠标左键/中键/右键动作可配置。
- 滚轮缩放并冻结放大区域。

RCopy 可以按“历史 -> 多格式 -> 缩放 -> 编辑器”的顺序补。

### OCR

RCopy 和 PowerToys Text Extractor 的核心机制接近，都是框选、系统 OCR、复制结果。RCopy 已额外提供 OCR 结果窗口。可补的细节：

- 设置首选 OCR 语言，而不是仅使用用户配置默认语言。
- 框选过程中按住 `Shift` 移动选区。
- 在设置页提示已安装/未安装 OCR 语言包，并提供排障说明。

### 窗口置顶

RCopy 已实现前台窗口 `HWND_TOPMOST` 切换。PowerToys 的体验更完整：

- 置顶窗口边框高亮，颜色/透明度/粗细可配置。
- 排除应用列表。
- 游戏模式下不启用。
- 标题栏右键菜单入口。

RCopy 短期可以先做边框高亮和排除列表。标题栏菜单会涉及更深的窗口/Shell 集成，可后置。

### 保持唤醒

RCopy 当前是简单开关。PowerToys Awake 的关键差异是模式完整：

- 被动、无限期、定时、到期时间。
- 是否保持屏幕常亮。
- 托盘图标反映当前模式。
- 独立 CLI，可跟随 PID 生命周期。

RCopy 适合先补定时和保持屏幕开关，再考虑托盘菜单快捷时长。

## 建议优先级

### P0：补强现有模块

- 吸色器颜色历史、多格式复制、滚轮放大。
- 保持唤醒支持定时、到期时间、保持屏幕。
- 置顶窗口增加视觉边框和排除列表。
- OCR 增加首选语言、Shift 移动选区、语言包诊断。
- 剪贴板增加“粘贴纯文本”“图片 OCR 粘贴”“粘贴为文件”动作。

### P1：与当前技术栈契合的新工具

- Screen Ruler：复用截图/overlay/像素采样能力，做边界和间距测量。
- Shortcut Guide：显示 RCopy 快捷键和常见 Windows 快捷键，提升可发现性。
- Mouse Highlighter / Find My Mouse：复用透明 overlay，实现成本可控。
- Crop And Lock 的 Screenshot 模式：静态裁剪窗口，与当前截图冻结帧模型接近。

### P2：高成本或偏离主线

- FancyZones、Keyboard Manager、Mouse Without Borders、File Explorer add-ons、PowerRename、Peek、PowerDisplay。
- 这些要么需要 Shell 集成，要么需要复杂兼容性测试，要么会把项目从“轻量原生小工具”拉向大型系统增强套件。

## 产品形态参考

PowerToys 的重要经验不是功能数量本身，而是统一体验：

- 每个模块都能单独启用/禁用。
- 快捷键都可配置，并且冲突时要给用户清晰提示。
- 系统级功能要有排除应用、游戏模式或权限失败说明。
- 需要后台常驻的功能尽量在托盘里提供快速入口。
- 设置页不是只放开关，还要解释当前能力边界，例如 OCR 语言包、Awake 锁屏限制、置顶管理员窗口限制等。

RCopy 如果继续保持 Rust + Slint + Win32 的轻量路线，建议把 PowerToys 当作“功能边界和体验细节库”，而不是完整复刻目标。

## 来源

- PowerToys GitHub 仓库 README（`v0.100.2`）：https://raw.githubusercontent.com/microsoft/PowerToys/v0.100.2/README.md
- PowerToys GitHub 最新 release API：https://api.github.com/repos/microsoft/PowerToys/releases/latest
- Microsoft Learn PowerToys 总览：https://learn.microsoft.com/en-us/windows/powertoys/
- Advanced Paste：https://learn.microsoft.com/en-us/windows/powertoys/advanced-paste
- Always On Top：https://learn.microsoft.com/en-us/windows/powertoys/always-on-top
- Awake：https://learn.microsoft.com/en-us/windows/powertoys/awake
- Color Picker：https://learn.microsoft.com/en-us/windows/powertoys/color-picker
- Text Extractor：https://learn.microsoft.com/en-us/windows/powertoys/text-extractor
- Screen Ruler：https://learn.microsoft.com/en-us/windows/powertoys/screen-ruler
- Mouse Utilities：https://learn.microsoft.com/en-us/windows/powertoys/mouse-utilities
- Command Palette：https://learn.microsoft.com/en-us/windows/powertoys/command-palette/overview
- Crop And Lock：https://learn.microsoft.com/en-us/windows/powertoys/crop-and-lock
- Grab And Move：https://learn.microsoft.com/en-us/windows/powertoys/grab-and-move
- Light Switch：https://learn.microsoft.com/en-us/windows/powertoys/light-switch
- PowerDisplay：https://learn.microsoft.com/en-us/windows/powertoys/power-display
