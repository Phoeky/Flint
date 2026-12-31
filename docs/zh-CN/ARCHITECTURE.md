# Flint 架构概览

[English](../ARCHITECTURE.md) &nbsp;|&nbsp; **简体中文**

Flint 采用 **「常驻 Rust Daemon + 轻量多端客户端」** 架构。桌面端（Flutter Desktop）与命令行（`flint` CLI）共享同一个当前用户级本地服务，界面负责交互与渲染，所有持久化、权限守卫、模型调用与工作区操作均由 `flint-daemon` 统一裁决。

---

## 系统拓扑

```mermaid
flowchart TB
  subgraph Clients["客户端"]
    UI["Flutter Desktop (Hardware Skia)"]
    CLI["flint CLI"]
  end

  UI <-->|"本地受限 IPC"| D["flint-daemon<br/>会话 · 调度 · 审批 · 恢复"]
  CLI <-->|"本地受限 IPC"| D

  D <--> DB["flint-storage<br/>SQLite WAL · FTS5 · BLAKE3 Blob"]
  D <--> Keys["系统密钥库<br/>DPAPI / Keychain / Secret Service"]
  D --> Core["flint-core<br/>BYOK 协议 · 原生工具 · MCP · 权限 · Stop Hook"]
  D --> Host["flint-cli-host<br/>ConPTY / POSIX PTY 进程托管"]
  Core --> Repo["工作区 / 隔离 Git Worktree"]
```

---

## 核心模块与边界

| 模块 | 职责 | 边界约定 |
| --- | --- | --- |
| `crates/protocol` | IPC 控制帧、事件流定义与 Dart 绑定生成 | 唯一协议源，禁止手改生成文件 |
| `crates/storage` | SQLite WAL、FTS5 全文检索、BLAKE3 大对象外置、写前快照与费用账本 | 仅由 Daemon 持有与读写 |
| `crates/core` | 四大 BYOK 适配器、价目表与计量、原生工具、MCP 客户端、三级权限、Stop Hook | 与桌面框架完全解耦 |
| `crates/cli-host` | Windows ConPTY / POSIX PTY 进程托管与有界环形终端缓冲 | 终端输出仅作诊断展示，不作为授权依据 |
| `crates/daemon` | 会话与任务调度、崩溃恢复、Git Worktree 隔离、系统凭据管理、本地 IPC | 独立于窗口存活，持有全部执行权限 |
| `crates/cli` | 与桌面同源的薄命令行客户端 | 不重复实现引擎，不直连数据库 |
| `apps/desktop` | 原生桌面工作台与平台托盘壳 | 仅通过受限本地 IPC 与 Daemon 通信 |

---

## 生命周期与通信

- **常驻服务与托盘**：桌面端启动时自动拉起并连接同目录的 `flint-daemon`。关闭窗口默认最小化到系统托盘，后台任务继续运行；执行完全退出时会先检查活跃任务，确认后优雅回收任务、刷新 WAL 检查点再停服。
- **本地受限 IPC**：Windows 使用当前用户 SID 限制的 Named Pipe，Linux / macOS 使用私有目录（`0700`）内的 `0600` Unix Domain Socket，不监听任何公网端口。
- **事件流与断线续传**：客户端通过递增事件游标订阅实时增量（思考、工具调用、计划步骤、审批请求、正文与用量）；断线重连后从最后确认位置续拉，不会重复触发已提交的写操作或审批。
- **托管终端流**：外部进程输出经有界环形缓冲（5 MB）按固定节拍合帧推送，避免高频日志拖慢 UI，且不污染主对话上下文。

---

## 存储与恢复

- **持久化结构**：SQLite 以 WAL 模式记录会话目录、轮次正文、事件日志、任务检查点、文件快照引用与精确计量明细。
- **大对象外置**：超过 4 KiB 的工具输出与 Diff 自动转为 BLAKE3 内容寻址 Blob 独立存储，列表仅加载摘要，展开时按需分页读取。
- **中断与重启恢复**：服务重启或任务中断时，未决审批会被自动撤销，已推进的计划步骤、变更文件与阶段摘要经脱敏后作为下一轮的历史上下文恢复，避免重启后丢失任务进度。

---

## 安全与执行边界

权限判定（`crates/core/src/permission.rs`）在每次实际副作用之前执行。模型输出、项目规则、工具返回或终端文本均不能自行授予权限。

| 权限级别 | 覆盖操作 | 强制约束 |
| --- | --- | --- |
| **L1 只读** | 文件读取、目录浏览、代码检索、只读 Git 查询 | 严格校验真实规范化路径，拒绝符号链接逃逸与越界遍历 |
| **L2 可逆写入** | 新建与修改工作区文件 | 每轮首次改写前强制落盘快照并记审计，支持按轮无损 `/undo` |
| **L3 高危 / 外联** | 文件删除、受控命令、网页抓取、MCP 调用、Git 推送、外部 CLI | 逐次完整披露目标、参数、影响与风险；单次授权不永久放行 |

- **自主执行模式（`FullAuto`）**：在工作区内免去重复的人工确认以提升连续开发效率，但仍强制保留 L2 写前快照、编排委派文件范围约束与工作区越界硬拦截。
- **Git Worktree 隔离**：Git 项目自动在独立任务分支和 Worktree 目录中执行修改，不覆盖主目录未提交改动；审查、提交、合并、推送与清理均通过显式审批完成。非 Git 目录明确标注为直接修改。
- **确定性 Stop Hook**：任务宣称完成前自动核对预设验证检查，失败或未通过时反馈精简诊断进入有界修复。

---

## 凭据管理

各平台统一使用操作系统原生密钥库，并将凭据与厂商标识、协议类型及规范化端点绑定，绝不回退到明文存储：

| 平台 | 凭据后端 |
| --- | --- |
| **Windows** | 当前用户范围 DPAPI |
| **macOS** | 系统 Keychain |
| **Linux** | Secret Service (`libsecret`) |

---

## 相关文档

- 协议与计费机制：[BYOK 协议与计量说明](PROTOCOLS.md)
- 命令行用法：[CLI 参考手册](CLI.md)
- 安全策略：[SECURITY.md](../../SECURITY.md)
