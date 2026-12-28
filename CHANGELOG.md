# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.8.1] - 2026-12-28

### Fixed
- Release 版静态链接 MSVC 运行库，干净 Windows 环境无需另装 VC++ Redistributable，
  修复 winget 自动安装验证在 `--register-assoc` 阶段因缺少 `VCRUNTIME140.dll` 弹窗超时的问题

## [0.8.0] - 2026-12-22

### Added
- 打印当前图片：`文件 → 打印` 或 `Ctrl+P`，系统打印对话框等比居中输出，复用当前上屏纹理（含 EXIF 与用户旋转）
- 更新检测与提示：WinHTTP 请求 GitHub 最新 release，启动时延迟检查并 24 小时节流；
  发现新版本时在「帮助」菜单旁提示，`帮助 → 获取更新` 可查看结果并跳转发布页下载；
  设置面板新增「启动时检查更新」开关

## [0.7.0] - 2026-12-21

### Added
- 统一缩略图缓存（EXIF 内嵌图 → 系统缩略图，单飞、按字节 LRU、指纹失效）：启动占位、缩略图条与连续翻页共用
- Windows 安装器（Inno Setup，per-user 装到 `%LOCALAPPDATA%\Programs\FastView`）：开始菜单/可选桌面快捷方式、
  「应用和功能」卸载项；安装时可选登记文件关联与默认应用能力，卸载时清理全部写入的键
- 文件关联登记升级：除「打开方式」候选外，同时写入 `Capabilities` / `RegisteredApplications`，
  使 FastView 出现在 Windows「默认应用」列表
- 设置面板新增「默认应用」：已登记时显示「设为默认」按钮，跳转系统默认应用设置（Win11 不允许静默接管）
- 安装版与便携版分工：安装目录存在 `fastview.installed` 时应用不再自行写注册表，由安装器/卸载器全权负责；
  便携版首次启动仍自行登记
- 新增 `--register-assoc` / `--unregister-assoc` 命令行供安装器与卸载器复用同一套注册表逻辑
- Release 新增 `FastView-Setup-<version>-x64.exe`、`SHA256SUMS.txt` 与 winget 清单（`wsyqn6.FastView`），
  配置 `WINGET_TOKEN` 时自动提交 winget-pkgs PR；保留便携 zip

### Changed
- 升级官方 `gpui` / `gpui_platform` 0.3.0，保留拖动期间材质降级

## [0.6.0] - 2026-12-17

### Added
- 鼠标侧键（后退/前进）切换上一张/下一张
- 设置新增「鼠标滚轮」：默认翻页（`Ctrl+滚轮` 以光标缩放），可切回滚轮缩放（`Ctrl+滚轮` 翻页）
- 键盘补充 `PgUp`/`PgDn` 翻页、`Home`/`End` 首末张；按住 `Space` 显示抓手光标（左键拖动平移）
- 光标空闲自动隐藏：鼠标静止 2 秒且停留在图片区时隐藏，移动 / 点击 / 滚轮 / 侧键恢复；打开浮层或窗口失焦会恢复
- 当前目录自动刷新：监听图片文件增删改名，合并连续变化后更新列表与缩略图；保留当前图片与页码，当前文件被删除时切到邻近图片，目录清空时保留已显示画面并清空缩略图

### Changed
- 快速连续翻页（滚轮 / 方向键 / 侧键）合并解码：未命中缓存时只解最后一张，中间页不再白解；缓存命中仍即时上屏，单次翻页无额外延迟；连续翻页未命中时先用 EXIF 内嵌缩略图做低清预览，没有内嵌缩略图时退回 WIC 1/8 最低档解码（单任务只追最新目标，滚动停止后再解全清图）；每次翻页爆发结束输出一行 `[PERF] burst` 汇总（页数、预览展示/缺失/丢弃、最慢耗时）
- 统一性能日志：`[PERF]` 一行一个阶段（首帧、首图解码、开图/取消、换档、补清晰、旋转、慢预取、缩略图、目录重扫、内存），超过参考指标标 `SLOW`；缓存命中与正常预取不写，避免刷屏

## [0.5.0] - 2026-12-16

### Added
- 支持播放 GIF 动图：全部帧在后台解出并按显示尺寸缩放，按帧延时循环播放；上限 240 帧 / 48 MB，延时 <20 ms 的帧按 100 ms 处理
- 双击在「适应」与「100%」间切换，光标下的点保持不动；小图（适应即 100%）改为切「填充」，避免双击无反应
- 启动占位改为按时序判断：正式结果未就绪时才先上 EXIF 内嵌缩略图（120~160 px，<10 ms），不再依赖像素阈值——常见尺寸图片不会闪一次糊图

### Changed
- 缩略图条按可视区懒加载：打开大目录不再一次性解前 512 张，滚动时提前 ±16 张准备；取不到缩略图的文件不再逐帧重试
- 预取按翻页方向排序并补到第二张：连续翻页不再撞上未预取的图片，跳转/首次打开仍只补前后各一张
- 选档改为按「图片在视口的实际显示尺寸」计算：竖图、全屏、改过窗口比例时不再按视口宽度白解 1~2 档
- 纹理改为「原图宽 / 1/2ⁿ」的档位制：同一需求永远对应同一张纹理，缓存键是 (路径, 角度, 档位)，
  不再按 256 量化宽度攒出近邻纹理
- 换档决策收敛为一个纯函数（保持 / 换缓存纹理 / 解码一档）：升档看「当前档覆盖不了需求」，
  降档看「need × 2 ≤ 纹理宽」，两者之间是 7% 死区，边界不再来回切
- 缓存查询改为「先目标档、再向更清晰借档」，切回放大过的图仍立即显示；占位缩略图不再写入缓存

### Fixed
- 启动首图后紧跟一次多余解码：预解码按猜测视口选档，实际视口大 6.6% 就越过 7% 容差，
  36MP 竖图多花 558 ms；预解码留 10% 余量，首图清晰时间约 1.08 s → 0.6 s
- 32MP+ 图片全屏查看时按视口宽度选中全尺寸档，单张纹理占用 140 MB
- 启动预解码结果常在窗口就绪后几十毫秒才到，被丢弃后重复解码，首图多花约 500 ms
- 预解码按方形视口加 1.25 冗余猜测、且把 256 量化带进选档，32MP 竖图多解两档（1/2 而非 1/8）
- 同一解码档位被反复整图解码：100% 附近连续缩放时同一张 1/1 被解了 3 次（1.9 s / 281 MB），
  改为档位缓存后只解一次（0.67 s / 140 MB）
- 放大到 100% 以上时每帧判定「还差一点」并反复命中缓存空转

## [0.4.0] - 2026-12-04

### Added
- 单实例：已有进程接收新打开的图片路径，并置前已有窗口，不再重复启动
- gpui 查看器：WIC DCT 分级预览、按字节预算的纹理 LRU 与预取
- 系统缩略图条、目录翻页与只读 ZIP 直读
- 自绘标题栏 / 菜单、云母 / 亚克力材质与透明度调节、中英文案
- 照片信息浮层、minimap、设置面板与完整快捷键
- 启动时检查并按需静默注册为受支持图片格式的“打开方式”候选（不接管默认程序）

### Changed
- 首图解码与 gpui 启动并行，窗口就绪后直接复用预解码结果
- 首图后的邻居预取延后 250ms，切图仍立即预取
- 以 gpui 实现替换 egui；旧 egui 线归档至 `archive/egui`
- 配置迁移至 `%APPDATA%\fastview\gpui-settings.json`
- CI / Release 改为 Windows-only，并修复 tag 版本号注入
- 「获取更新」改为打开 GitHub 发布页，不自动下载或替换程序
- 升级 gpui 到 1.30.2
- release 构建隐藏控制台，默认写文件日志

### Fixed
- 旋转先复用当前纹理，后台再补目标档
- 缓存命中直接换纹理，避免重复解码

## [0.3.1] - 2026-05-10

### Changed
- Removed test_update_server binary configuration from Cargo.toml
- Updated auto-update UI integration with improved dialog handling

### Fixed
- Resolved clippy warnings for unnecessary casts
- Fixed code formatting issues in updater module

## [0.3.0] - 2026-04-26

### Added
- Image resource reuse optimization to eliminate duplicate decoding
- GenerateThumbnailFromCache command for cache-based thumbnail generation
- Graceful fallback mechanism when thumbnail cache miss occurs

### Changed
- Optimized thumbnail loading to visible range only (significant performance improvement)
- Standardized thumbnail sizes to 100px for navigation and bottom bar
- Increased prefetch priority to improve cache hit rate
- Removed preload restriction for better cache performance
- Optimized GitHub Actions CI workflow configuration

### Fixed
- Resolved clippy manual_div_ceil warning in example code
- Implemented graceful error handling for thumbnail cache operations

## [0.2.8] - 2026-04-25

### Added
- Drag and drop support for opening images
- Automatic EXIF orientation correction
- Chinese language support with proper font rendering
- Modular code structure (types, fonts, app, main)

### Fixed
- Image zoom jumping issue when switching modes
- Chinese character display problems
- Compilation errors in initial setup

### Changed
- Migrated from Tauri to pure Rust + Eframe
- Improved image loading with EXIF support
- Enhanced zoom mode transitions

## [0.1.1] - 2026-04-07

### Initial Development Release

#### Features
- Fast image viewing with instant startup (< 1 second)
- Support for 8+ image formats (JPEG, PNG, GIF, WebP, BMP, TIFF, ICO, AVIF)
- Multiple zoom modes: Fit, Fill, Original, Custom
- Image rotation (90° clockwise/counterclockwise)
- Fullscreen mode
- Drag mode for panning large images
- Thumbnail preview for zoomed images
- Keyboard shortcuts for all major actions
- Settings persistence (language, cache size)
- Cross-platform support (Windows, Linux, macOS)
- Modern UI powered by egui
- Image caching for better performance
- Status bar with image information

#### Technical
- Built with Rust for safety and performance
- Minimal dependencies (~5MB release binary)
- Low memory footprint (< 20MB)
- Configurable cache management
- Bilingual support (English/Chinese)

---

## Version Guidelines

### Version Numbering

- **MAJOR** version for incompatible API changes
- **MINOR** version for backwards-compatible functionality additions
- **PATCH** version for backwards-compatible bug fixes

### Change Categories

- **Added** - New features
- **Changed** - Changes in existing functionality
- **Deprecated** - Soon-to-be removed features
- **Removed** - Removed features
- **Fixed** - Bug fixes
- **Security** - Security improvements
