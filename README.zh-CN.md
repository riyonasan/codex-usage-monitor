![Windows](https://img.shields.io/badge/platform-Windows-blue)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)

[English](README.md) | **简体中文**

# Codex Usage

<img src=".github/codex-usage-icon.png" alt="Codex Usage 图标" width="96" height="96">

![运行效果](.github/animation.gif)

一款轻量级的 Windows 原生任务栏小组件，用于监控 Codex 用量，并可选择同时显示 Claude Code 和 Google Antigravity 用量。

它常驻任务栏，无需打开 Codex 应用或账户用量页面，就能随时查看 Codex 用量窗口还剩多少。

## 功能亮点

- 显示当前 Codex **5 小时**用量窗口
- 显示当前**每周**用量窗口
- 支持简体中文界面，明确显示剩余用量和重置倒计时
- 可同时显示 Claude Code 用量
- 可显示 Google 5 小时及每周 Gemini 配额窗口中的 Antigravity 模型用量
- 实时显示各项限额的重置倒计时
- 可在剩余配额为 10%、20% 或 30% 时发出提醒；每个重置窗口只提醒一次
- 可分别控制 5 小时和每周用量行的显示
- 小巧的原生组件，直接嵌入 Windows 任务栏
- 使用一个与桌面应用一致的系统托盘图标
- 左键单击托盘图标可显示或隐藏任务栏组件
- 右键菜单支持刷新、监控服务、用量行、配额提醒、更新频率、语言、开机启动、组件显示和软件更新等设置
- 支持多显示器任务栏，可将组件放到指定屏幕的任务栏中

## 适用人群

本应用适合已经在 Windows 上**安装并登录 Codex CLI 或 Codex 应用**的用户。

Codex 默认启用，应用会读取 Codex 使用的同一份本地登录凭据。

Antigravity 也是可选功能。若要显示其用量，请安装并登录 Google Antigravity，然后在右键菜单的**监控服务**中启用 **Antigravity**。

如果你希望始终看到自己离用量上限还有多远，而不必反复打开其他页面，这款工具会很合适。

## 系统要求

- Windows 10 或 Windows 11
- 已安装并完成身份验证的 Codex CLI 或 Codex 应用
- 可选：已安装并完成身份验证的 Claude Code
- 可选：若需查看 Antigravity 用量，需安装并登录 Google Antigravity

通过 WSL 使用 Claude Code 也受支持。监控器可以从 Windows 或 WSL 环境读取 Claude Code 凭据。

## 安装

如需按用户安装，请从[最新版本](https://github.com/riyonasan/codex-usage-monitor/releases/latest)下载 `install.ps1`，然后运行：

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\install.ps1
```

安装程序会校验发布文件的 SHA256，并在无需管理员权限的情况下安装到 `%LOCALAPPDATA%\Programs\CodexUsage`。它还会创建开始菜单快捷方式，并在 Windows“已安装的应用”中添加卸载项。

如需便携使用，可从同一版本页面下载 `codex-usage.exe`，放在任意具有写入权限的目录中运行。你也可以在本地构建：

```powershell
cargo build --release
```

本地构建的可执行文件位于 `target\release\codex-usage.exe`。

## 卸载

可在 Windows“设置”>“应用”>“已安装的应用”中卸载 **Codex Usage**，或运行：

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$env:LOCALAPPDATA\Programs\CodexUsage\uninstall.ps1"
```

卸载时会保留 `%APPDATA%\CodexUsage\settings.json`。如需同时删除设置，请显式添加 `-RemoveSettings`。有关升级、便携版、开机启动和 WinGet 的说明，请参阅[安装机制](docs/installation.md)。

## 使用方法

运行：

```powershell
codex-usage
```

启动后，它会出现在任务栏和通知区域的系统托盘中。

- 拖动左侧分隔线可移动任务栏组件
- 在多显示器环境中，可将组件拖到另一个 Windows 任务栏，从而移动到对应屏幕
- 暂时断开显示器不会清除首选项。如果重新连接后 Windows 设备 ID 的末尾发生变化，组件会尝试返回唯一匹配该型号的任务栏。检测到同型号的多个任务栏后，为防止误选，组件只接受完全匹配的 ID，直到你重新选择显示器。若未自动恢复，请在右键菜单中重新选择显示器。
- 右键单击任务栏组件或托盘图标，可设置刷新、监控服务、用量行、配额提醒、更新频率、开机启动、重置位置、语言、软件更新和退出
- 左键单击托盘图标可显示或隐藏任务栏组件
- 如需登录 Windows 后自动运行，请在右键菜单中启用“开机启动”

### 监控服务

通过右键菜单中的**监控服务**选择组件要显示的独立服务。这些服务不是互斥模型，因此可以同时监控多个账户：

- **Codex** 默认启用
- **Claude Code** 在已安装并登录 Claude Code CLI 时，可与 Codex 同时显示或单独显示
- **Antigravity** 可与其他提供商同时显示，也可作为独立服务列单独显示

显示多个服务时，每个服务都有自己的用量条和对应的文字颜色。Antigravity 会优先使用 Google 的 Gemini 配额摘要，必要时回退到模型配额数据。

Claude 桌面客户端与 Claude Code CLI 使用相互独立的本地登录状态。只登录 Claude 桌面客户端不会启用 Claude Code 监控。检测不到受支持的 Claude Code CLI 凭据时，菜单会以禁用状态显示 **Claude Code（需登录 CLI）**，并自动关闭该服务。

### 系统托盘图标

无论启用了多少服务，应用始终只显示一个托盘图标，并使用与可执行文件及桌面快捷方式相同的内嵌图标。

将鼠标悬停在托盘图标上，会显示所有已启用服务的紧凑用量摘要。左键单击可显示或隐藏任务栏组件，右键单击可打开设置菜单。

### 用量显示与提醒

在右键菜单的**显示用量**中，可同时显示两个配额周期，也可只显示其中一个。应用始终会保留至少一行。

在**配额提醒**中，可选择剩余配额为 10%、20% 或 30% 时提醒。提醒默认关闭。每个提供商的每个配额窗口只会提醒一次，直到重置时间发生变化；即使应用重启，也不会重复提醒。

简体中文界面的紧凑任务栏行使用 `5h` / `7d`、一条连续进度条、剩余百分比，以及 `18:30重置` 或 `07/17重置` 这样的具体本地重置时间。

### Codex 消耗速度

用量条长度和百分比表示剩余额度，颜色表示消耗速度。右键选择“消耗速度与每日预算”查看两种额度的可用速度、预计速度、预计用尽时间或重置时的余额，以及上次获取时间。余额从 100% 降到 99% 计为 1 点。

- 5h 采用最近 15 分钟和 60 分钟的每小时消耗，权重分别为 60% 和 40%。只有一段有效时只用该段。缺乏观测时，暂按剩余额度比例除以剩余时间比例判断，低于 0.75 为红色，低于 1 为黄色。
- 7d 按上次获取时间往前计算三个 24 小时的消耗，权重从近到远为 50%、30%、20%，跳过缺失的日期后重新分配权重。最近 24 小时的观测不足时暂缓预测。至少有 1 小时记录时可查看观测期间的平均值。
- 允许速度等于剩余额度除以剩余小时数或天数。预测速度超过允许速度时为黄色，超过 1.30 倍（5h）或 1.25 倍（7d）为红色。当期余额为零时直接显示红色。降低警告级别需要连续两次新的有效读数。每种额度在同一周期内，每个已选阈值只提醒一次。重置时间未知时会记录获取时间。补齐重置时间后只继承同一周期的提醒记录，切回已提醒的阈值时不会重复提醒。
- 预计余额等于当前余额减去预计速度乘以剩余时间。预计余额至少 20 点时显示蓝色，低于 15 点时解除。5h 至少需要连续观测 60 分钟，7d 需要 24 小时。按 5h 两段中较快的速度或 7d 最近一天的速度推算，也要剩下至少 15 点。此外，恢复到此前 45 分钟（5h 的两段均可测时）或前两天中任一有效日（7d）的消耗速度，也不能在重置前耗尽。灰色表示暂缓判断，缺少该额度时显示 `--`。
- 默认每 15 分钟刷新。5h 的 15 分钟和 60 分钟计算分别允许最长 20 分钟和 65 分钟的观测间隔。7d 比较同一周期内相隔 24 小时的累计用量。两端均有实测时，夜间休眠不影响差值。需要插值时，仅检查跨越该边界的两次观测，间隔超过 2 小时则不插值。若最近一天的边界不可靠，暂缓预测且不显示蓝色。倒计时不会改变预测。超过刷新间隔的两倍（至少 30 分钟）或已到重置时间时等待新数据。休眠和任务量突变会影响准确性。

历史记录保存在 `%LOCALAPPDATA%\CodexUsage\pace-history.json`，包括两种额度的时间、使用率、重置时间及警告状态。保留有效的旧版每周记录，不保存凭据和提示词。若能获取 Codex 账户 ID，历史记录和已提醒额度的设置只保存用于比对账户的 SHA-256 摘要，不保存原始 ID 或令牌。重新登录同一账户会保留历史。确认切换账户后，清除原有 Codex 用量记录、警告、重试次数及已提醒状态。没有 ID 时无法确认账户切换。

### 每周额度与校正效率

默认不收集统计，也不显示效率。右键选择“显示用量”，开启“每周额度”和“校正效率”，关闭“5 小时额度”。首次启用时确认本地收集说明。上行保留每周用量条和速度颜色，下行显示校正效率。三个选项同时开启时，指数显示在两行右侧。

右键打开“Codex 统计”→“效率对比周期”，可选择当前测量区间开始前的 7、14 或 28 天，默认为 28 天。收集期间也可切换，程序会使用已保存的统计数据重新计算。导入范围可单独设为 35 天。

把鼠标悬停在任务栏组件上即可查看实测效率 A 和校正效率 B。A 是本机每消耗 1 点共享周额度所记录的输出令牌数，满 5 点可显示参考值。总体比值以所选周期内有效区间的总输出除以总消耗点数为基准 100。B 以同一周期内模型构成、推理强度、速度、Persistent 模式以及输入和缓存比例相似的区间为 100。90 表示每点输出比相似区间少 10%。不足 10 点、没有跨至少两个 UTC 日期的三个相似区间或记录缺失时，显示“—”和原因。“≈”表示包含归类不明的输出。请结合取整范围理解，其他设备和普通聊天也会影响结果，不能据此断定价格变化。

隐藏效率不会停止收集。可在“Codex 统计”中停止收集、更改导入范围或删除记录。默认导入最近 35 天，这不是自动清理期限。删除源日志后统计仍会保留。请勿公开数据库和密钥。参阅[数据库说明](docs/statistics-schema.md)和[只读分析示例](docs/ai-analysis-guide.md)。

## 诊断

如需排查启动或显示问题，请运行：

```powershell
codex-usage --diagnose
```

日志将写入：

```text
%TEMP%\codex-usage.log
```

日志会记录应用版本、安装渠道、可执行文件路径、轮询失败类别和重试时间，但不会记录访问令牌或凭据内容。有关任务栏错误标签及恢复步骤，请参阅[故障排除](docs/troubleshooting.md)。

设置保存在：

```text
%APPDATA%\CodexUsage\settings.json
```

## 账户支持

Codex 用量来自本地 Codex 安装中已登录的账户。可选的 Claude Code 监控功能支持 Claude Code 本身所支持的账户类型。

截至 **2026 年 3 月 19 日**，Anthropic 的 Claude Code 设置文档说明：

- **支持：** Pro、Max、Teams、Enterprise 和 Console 账户
- **不支持：** 免费 Claude.ai 方案

如果 Anthropic 以后调整 Claude Code 的可用范围，只要用量数据仍通过相同的身份验证端点提供，本应用会跟随 Claude Code 的支持范围。

## 隐私与安全

本项目是**开源软件**，你可以直接检查它的具体行为。

应用读取的内容：

- `~/.claude/.credentials.json` 中的本地 Claude Code OAuth 凭据
- 如果设置了 `CLAUDE_CONFIG_DIR`，读取该目录中的 Claude Code 凭据文件
- 必要时，已安装 WSL 发行版中的同一凭据文件
- 启用 Codex 时，读取 `$CODEX_HOME/auth.json` 或 `~/.codex/auth.json` 中的本地 Codex 凭据
- 启用 Antigravity 时，读取 Windows 凭据管理器中目标为 `gemini:antigravity` 的本地 OAuth 令牌

应用通过网络发送的请求：

- 请求 Anthropic 的 Claude 端点，以读取用量和速率限制信息
- 启用 Codex 时，请求 ChatGPT 的 Codex 用量端点，以读取 Codex 用量和速率限制信息
- 启用 Antigravity 时，请求 Google Cloud Code / Antigravity 端点，以读取 Antigravity 配额信息
- 仅在使用软件更新检查或自更新功能时请求 GitHub
- 如果设置了 `HTTPS_PROXY`、`HTTP_PROXY` 或 `ALL_PROXY` 等代理环境变量，上述出站请求可能通过代理发送

应用在本地保存的内容：

- 组件位置
- 选中的任务栏或屏幕
- 组件显示状态
- 轮询频率
- 语言偏好
- 上次更新检查时间
- 可见的配额行和低配额提醒阈值
- 用于避免重复提醒的配额窗口通知键
- 显示模型偏好以及是否允许为认证和查询额度调用模型（默认关闭）
- 用户启用本地统计后，在 `%LOCALAPPDATA%\CodexUsage\stats.sqlite3` 中保存额度、响应令牌数、运行条件、时间和化名 ID。统计不保存正文、工具参数或凭据，也不调用模型

应用**不会**执行的操作：

- 不会将凭据发送到其他服务器
- 不使用独立的后端服务
- 不上传统计数据或遥测信息
- 不上传项目文件
- 不直接修改 Codex 凭据文件
- 不读取或复用 Claude 桌面客户端的认证数据

注意：

- Codex 认证失败时请使用 `codex login` 重新登录。应用会监测实际的 `auth.json` 文件，发现变更后自动重试。Claude Code 请在 `claude` 中使用 `/login`。
- 只有在设置中明确允许后，应用才可能为刷新认证而运行 Codex 或 Claude CLI（包括 WSL 中的 Claude），或调用 Claude Messages API 补充额度信息。这些操作可能消耗额度或产生费用。
- 如果 Antigravity 令牌过期，请打开 Antigravity 并重新登录。监控器不会写入 Windows 凭据管理器
- 便携版可以从本仓库下载最新版本进行自更新
- 代理必须可信，因为代理转发的用量请求会在 TLS 连接内包含 OAuth Bearer 令牌

## 工作原理

监控器会：

1. 查找已启用模型的登录凭据
2. 从 Anthropic、ChatGPT 和/或 Google Antigravity 端点读取当前用量
3. 将结果直接显示在 Windows 任务栏中
4. 保持组件与所选任务栏及托盘区域对齐
5. 在后台定期刷新

只有明确允许模型调用后，应用才可能读取 Claude Messages API 返回的速率限制响应头。

## 开源说明

本项目采用 MIT License。原始 [LICENSE](LICENSE) 及版权声明均予以保留。

Codex Usage 是 [CodeZeno/Claude-Code-Usage-Monitor](https://github.com/CodeZeno/Claude-Code-Usage-Monitor) 的持续维护衍生版本。感谢 Craig Constable 和上游贡献者创建原始项目。本仓库中的修改与上游维护者或 OpenAI 不存在隶属或背书关系。

如果你想检查程序行为或审核代码，仓库中提供了全部源码。
