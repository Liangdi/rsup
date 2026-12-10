<p align="center">
  <img src="https://raw.githubusercontent.com/Liangdi/rsup/main/assets/icon.svg" width="128" height="128" alt="rsup">
</p>

<h1 align="center">rsup</h1>

<p align="center">Rust 环境和全局 crates 管理工具</p>

<p align="center">
  <a href="https://crates.io/crates/rsup"><img src="https://img.shields.io/crates/v/rsup?style=flat-square" alt="Crates.io"></a>
  <a href="https://github.com/Liangdi/rsup/blob/main/LICENSE"><img src="https://img.shields.io/crates/l/rsup?style=flat-square" alt="License: MIT"></a>
</p>

> rsup is a lightweight native GUI for the local Rust development environment: toolchains, `cargo install`ed crates, registry mirrors and registry tokens, and the Cargo project it is opened in. It is built with Rust and GPUI.
> This README is in Chinese; the interface itself speaks Chinese and English, and switches in the sidebar.

## 简介

rsup 是一个用 Rust 和 GPUI（[gpui-kit](https://crates.io/crates/gpui-kit)）编写的桌面应用，用来查看和管理本地的 Rust 开发环境：

- **当前项目**：所在 Cargo 项目的版本、依赖和依赖树
- **工具链**：rustup 安装的工具链、组件和编译目标
- **全局包**：`cargo install` 安装的命令行工具
- **配置**：`~/.cargo/config.toml` 里的镜像源
- **Registry**：crates.io 和私有 registry 的登录 token

界面由 GPUI 原生渲染，不依赖 WebView。rsup 遵循 `RUSTUP_HOME` 和 `CARGO_HOME` 环境变量，安装、更新和卸载都通过本机的 `rustup` 与 `cargo` 完成。

## 界面

| 概览 | 工具链 |
| --- | --- |
| ![概览](https://raw.githubusercontent.com/Liangdi/rsup/main/assets/screenshots/overview.png) | ![工具链](https://raw.githubusercontent.com/Liangdi/rsup/main/assets/screenshots/toolchains.png) |
| **全局包** | **当前项目 · 依赖** |
| ![全局包](https://raw.githubusercontent.com/Liangdi/rsup/main/assets/screenshots/crates.png) | ![当前项目的依赖](https://raw.githubusercontent.com/Liangdi/rsup/main/assets/screenshots/project.png) |
| **依赖树** | **Registry** |
| ![依赖树](https://raw.githubusercontent.com/Liangdi/rsup/main/assets/screenshots/project-tree.png) | ![Registry](https://raw.githubusercontent.com/Liangdi/rsup/main/assets/screenshots/registry.png) |
| **配置中心** | **终端面板与深色主题** |
| ![配置中心](https://raw.githubusercontent.com/Liangdi/rsup/main/assets/screenshots/config.png) | ![终端面板](https://raw.githubusercontent.com/Liangdi/rsup/main/assets/screenshots/terminal.png) |

## 功能

### 概览

- rustup 的版本、默认工具链的 rustc 版本和编译目标；找不到 rustup 时给出安装命令
- `RUSTUP_HOME` 与 `CARGO_HOME` 实际生效的路径，标明来自环境变量还是默认位置，可以复制路径或在文件管理器中打开
- `RUSTUP_HOME` 与 `CARGO_HOME` 的磁盘占用

### 工具链

- 列出已安装的工具链：rustc 版本、安装路径，以及默认工具链和目录覆盖的标记
- 查看每个工具链已安装的组件（如 clippy、rustfmt、rust-analyzer）和编译目标
- 把某个工具链设为默认
- 检查更新，更新单个工具链或全部更新
- 按名称安装新的工具链，如 `nightly`、`1.85.0`

### 全局包

- 读取 `$CARGO_HOME/.crates2.json`，列出 `cargo install` 安装的包：名称、版本、可执行文件和安装来源（crates.io、其他 registry、Git 仓库或本地路径）
- 按包名或命令名搜索
- 向 registry 的稀疏索引查询最新版本，可以勾选多个包一起更新，也可以全部更新
- 检查更新之后，可以只显示有新版本的包，把它们从一长串里挑出来
- 更新沿用原来的安装参数（registry、features、profile、target），新版本替换旧版本
- 一起更新时逐个安装，其中一个失败不会中断，结束后在终端和提示里列出哪些没有更新、为什么
- 安装、更新时从命令输出里读出进度：状态栏和终端标题有一条进度条，配上当前阶段和数目（如“编译中 12/25”“下载中 · 3 个”），一次更新多个时这条条按整个批量推进，另有失败个数；cargo 编译时给出的是真实比例（已完成/总数），下载和 rustup 只数得出已完成的个数，那时进度条不停地走
- 卸载，执行前需要确认

### 当前项目

在 Cargo 项目里启动 rsup（在项目或其子目录里运行 `rsup`，或 `rsup <目录>`）会自动打开它；不在项目里时，在「当前项目」页点“选择目录”，或点该页右上角的文件夹按钮，选一个项目目录（换一个项目、关掉当前项目也在这两个按钮上，别的页面不出现它们）：

- 项目信息：包名和版本、edition、`rust-version`、许可证，以及项目使用的工具链（依次看 `rust-toolchain.toml`、目录覆盖和默认工具链，并标明它是否已安装）
- 依赖：列出直接依赖的用途（依赖、构建、开发）、来源（crates.io、其他 registry、Git 仓库或本地路径）、版本要求和 `Cargo.lock` 里锁定的版本；向 registry 的稀疏索引查询最新版本，标出可以更新的依赖，版本要求之外的新版本（如新的主版本）单独提示
- 检查更新之后，可以只显示有新版本的依赖，版本要求之外的也算在其中
- 更新依赖：更新所选、逐个更新或全部更新，执行的是项目工具链的 `cargo update`，只改动项目的 `Cargo.lock`，不改 `Cargo.toml`；逐个更新时其中一个失败不会中断，结束后列出哪些没有更新、为什么
- 依赖树：`cargo tree` 的结果，可以展开、折叠、按包名筛选（命中的部分在包名里高亮），可以选择是否包含开发依赖

查看不会改动项目：读取用的是 `cargo metadata --no-deps` 和 `cargo tree --locked`，项目还没有 `Cargo.lock`、或它与 `Cargo.toml` 对不上时，rsup 会说明原因，而不是替它生成。

### Registry

- 列出 crates.io 和 `$CARGO_HOME/config.toml` 里 `[registries.<name>]` 定义的每个 registry：索引地址，以及本机是否保存了它的 token
- 在行内登录或更换 token。token 保存到 `$CARGO_HOME/credentials.toml`（crates.io 写在 `[registry]` 下，其余写在 `[registries.<name>]` 下），文件只有当前用户可读；其余内容和注释保持原样
- 复制或移除 token。移除前需要确认，并且只删除本机保存的 token，不会在 registry 上吊销它
- 添加私有 registry：填写名称、索引地址和可选的 token，`[registries.<name>]` 会写入 `config.toml`，原文件备份为 `.bak` 文件
- 写在 `config.toml` 里的旧式 token 也会被识别，更换或移除时一并处理

### 配置中心

- 识别 `$CARGO_HOME/config.toml`（或旧版的无后缀 `config`）以及当前使用的源：官方默认源、字节 RsProxy、中科大 USTC、清华 TUNA，或自定义源
- 在菜单里一键切换镜像源。只有相关的 `[source.*]` 配置会被改动，其余内容和注释保持原样；写入之前原文件会备份为 `.bak` 文件
- 直接编辑并保存配置文件，保存之前校验 TOML 语法
- 配置文件不存在时可以一键初始化

### 终端面板与其他

- 安装、更新和卸载时，命令的输出实时显示在窗口底部的终端面板里，可以收起、清空或复制；任务进行中可以取消
- 深色和浅色主题
- 界面支持中文和英文，默认中文；侧边栏底部可以切换，选择记在 `~/.rsup/language`，下次启动照旧
- 状态栏显示默认工具链、当前镜像源和正在进行的任务：任务名、一条进度条、当前阶段和数目（如“编译中 12/25”）、用时，以及最近一行输出

### 多语言

界面上出现的每一句话都是 `locales/` 里的一个词条，`zh-CN.toml` 与 `en.toml` 各一份，编进二进制（`anycms-i18n`），运行时切换不重启。`src/i18n.rs` 记着当前语言，`tr!` 宏取词：

```rust
Label::new(tr!("nav.overview"));
Notification::warning(tr!("notice.cancelled", subject = job.subject));
```

加一种语言：在 `locales/` 放一份同名词条的 TOML，再把它加进 `src/i18n.rs` 的 `LANGUAGES`。测试要求两份文件的 key 和占位符一一对应，漏掉一条会直接失败。

## 安装

从 crates.io 安装：

```sh
cargo install rsup
```

也可以从源码构建，需要 Rust 工具链（建议使用最新的 stable 版本）；macOS 上还需要 Xcode 或 Command Line Tools。

```sh
git clone https://github.com/Liangdi/rsup.git
cd rsup
cargo build --release
./target/release/rsup
```

`cargo install` 不会应用仓库里 `[profile.release]` 的体积优化参数，这样装出来的二进制会比 `cargo build --release` 的大一些。

在 macOS 上，可以用 [cargo-bundle](https://crates.io/crates/cargo-bundle) 打包成应用或 DMG：

```sh
cargo bundle --release   # target/release/bundle/osx/rsup.app
scripts/dmg.sh           # target/release/bundle/osx/rsup-<version>.dmg
```

## 平台

目标平台是 macOS、Windows 和 Linux。目前 rsup 在 macOS 上开发和测试，另外两个平台还没有经过充分验证。


## 许可证

[MIT](https://github.com/Liangdi/rsup/blob/main/LICENSE)
