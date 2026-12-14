# Qubit Command 用户手册

[English user guide](user_guide.md) · [中文 README](../README.zh_CN.md) · [API 文档](https://docs.rs/qubit-command)

本手册介绍 `qubit-command` 0.12 版本，面向需要在 Rust 应用中管理外部进程、限制资源占用并处理取消和清理结果的开发者。

## 面向服务任务的受管执行

当服务需要限制命令并发、管理进程树生命周期，并明确知道资源何时清理完成时，使用受管 API。下面的最小流程为服务创建一个 `OperationManager` 和对应的 `CommandExecutor`，再运行仓库状态检查：

```toml
[dependencies]
qubit-command = "0.12"
qubit-operation = "^0.3"
```

<!-- doc-example:managed-service-quick-start:compile -->
```rust
use qubit_command::{Command, CommandExecutionConfig, CommandExecutor, CommandRunOptions, CommandRunner, ManagedCommandRunnerApi};
use qubit_operation::{ManagerOptions, OperationManager};

let manager = OperationManager::new(ManagerOptions::default())?;
let executor = CommandExecutor::new(manager, CommandExecutionConfig::default())?;
let output = CommandRunner::without_timeout()
    .run_managed(&executor, Command::new("git").args(&["status", "--short"]), CommandRunOptions::new())?;
println!("{}", output.stdout_lossy_text());
# Ok::<(), Box<dyn std::error::Error>>(())
```

默认配置允许 4 个 active reservation、64 个 queued reservation 和 64 个容量等待者。历史命名的 `max_queued_input_bytes` 默认值为 16 MiB，限制的是**所有 active 与 queued reservation 持有的文件字节估算总量**，并非仅限制队列。普通 `CommandRunOptions` 提交（包括 `stdin_bytes`）估算为 0。`CommandResourceRunOptions` 会对每个已提供的 stdin、stdout、stderr 文件的 metadata 长度求和。估算使用完整文件长度（包括截断前已有的输出内容），不移动文件游标；metadata 查询失败按 0 计，整数转换和求和采用饱和运算。这只是准入估算，不限制进程内存、缓冲的 stdin 或实际输出。容量等待者尚未取得 reservation，因此不计入预算；但等待中的调用方仍可能持有输入。

因此，`max_queued_input_bytes` 为 0 时，估算为 0 的提交仍可准入，包括普通 stdin 字节缓冲；非零长度的资源文件会被拒绝。`max_queued` 为 0 会禁用排队，但空闲 active 槽仍可立即接纳任务；`max_waiters` 为 0 会禁止注册容量等待者。`max_active` 不能设为 0。只要 reservation 记录仍存在，其字节就继续计入：仅释放 owner、但仍有 lease 时不会回收；取到 operation outcome 也不能证明 reservation 已移除。以上均为 executor 本地限制；应用级 operation 数量限制仍由共享的 `OperationManager` 配置。

`max_diagnostics` 为兼容配置结构而保留，但没有效果：executor 不读取它，设为 0 与其他值行为相同。停止的 operation 只有一个诊断槽，重复的停止诊断不会再次发布。这不代表所有 operation 的诊断总内存有上限。

受管执行默认使用 `ProcessTreePolicy::Managed`，不依赖是否配置 timeout 或 cancellation。只有在应用明确只管理直接子进程时才选择 `ProcessTreePolicy::DirectChild`。该策略适用于受管入口；旧的 `CommandRunner::run` 和 `run_with` 仍保留原有生命周期契约。

### 分开观察命令结果和资源结算

调用方需要区分命令结果与资源清理时，使用 `CommandExecutor::submit` 或 `submit_in`。`wait_outcome` 取出一次性的命令结果，`wait_settlement` 则等待稳定的清理报告。命令成功不代表 helper 和 owned 文件都已经释放。[collect 示例](../examples/managed_collect.rs)在父 `OperationScope` 中提交操作，把 handle 转到 async 视图，先等 outcome，再单独查看 settlement。不要让有限的同步 worker 阻塞等待依赖同一 worker pool 才能执行的工作。

同步与异步 handle 共用同一个 outcome 接收端；取结果前可通过 `into_async` 或 `into_sync` 转换。涉及资源的操作应保留 handle 或只读 observer，直到确认 settlement。`SettlementStatus::RecoveryRequired` 表示存在恢复相关证据，但不保证应用一定能取得 recovery handle。先检查 manager 总报告中的 `status`、`effects`、`effect_overflow`、恢复计数和截断标记，再检查存在时 `external_settlement` 中的对应状态、effects、计数、溢出和截断信息。看完两份报告后，再单独检查 manager 总报告的 `recoveries`，只处理其中实际提供给本 managed command 流程的 handle。adapter 可能已经执行恢复逻辑：其 `external_settlement.recovery_count` 大于零，但外部报告和 manager 总报告的 `recoveries` 数组都为空，因此应用没有可重试的 handle。根据两份报告里的释放和 effect 证据判断何时可以删除暂存文件；不能只因 recovery handle 数组为空就删除。

受管命令停止时，应保留具体的 `CommandOperation` 或 `AsyncCommandOperation`，直到完成两阶段观察。`Stopped` outcome 只有停止报告，不含 `CommandOutput`；不要自行补造退出状态。先等待 settlement，再调用 `take_stop_diagnostic`，因为后台清理会在结算过程中发布可选诊断。该方法返回 `Option<CommandError>`，内容只能取出一次；返回 `None` 不会撤销或否定已经观察到的停止。检查诊断中的停止原因、`cleanup_failures()` 和 `captured_output()` 元数据。捕获的字节可能不完整，应分别查看每个流是否截断、是否观察到 EOF；EOF 只说明采集状态，不代表命令成功。原始字节可能含敏感信息，应用应按自身策略保留或披露，不要默认写入日志。只读 operation observer 没有取回此命令诊断的接口；`into_async` 与 `into_sync` 会保留访问能力，`into_inner` 则会放弃它。保留 settlement 报告；若状态为 `RecoveryRequired`，按应用的恢复流程处理。

下面的同步辅助函数展示观察顺序，并把 outcome、settlement 和可选诊断交还调用方。恢复和捕获字节的处理仍由调用方负责：

<!-- doc-example:managed-stop-diagnostic:compile -->
```rust
use std::sync::Arc;
use qubit_command::{CommandError, CommandOperation};
use qubit_operation::{OperationOutcome, SettlementReport};

fn observe_stopped_command(
    mut handle: CommandOperation,
) -> Result<(
    OperationOutcome<qubit_command::CommandOutput, CommandError>,
    Arc<SettlementReport>,
    Option<CommandError>,
), Box<dyn std::error::Error>> {
    let outcome = handle.wait_outcome()?;
    let settlement = handle.wait_settlement()?;
    let diagnostic = if matches!(&outcome, OperationOutcome::Stopped(_)) {
        handle.take_stop_diagnostic()
    } else {
        None
    };

    if let Some(error) = diagnostic.as_ref() {
        if let Some(captured) = error.captured_output() {
            let _metadata = (
                captured.stdout().len(),
                captured.stdout_truncated(),
                captured.stdout_complete(),
                captured.stderr().len(),
                captured.stderr_truncated(),
                captured.stderr_complete(),
            );
        }
        let _cleanup_failures = error.cleanup_failures();
    }
    // 将 RecoveryRequired 及其 recovery handles 交还应用处理。
    Ok((outcome, settlement, diagnostic))
}
```

### 用 session 流式处理命令

启用 crate 的 `async` feature 后可调用 `start_session`。session 为 stdin、stdout 和 stderr 提供独立字节端点。stdout 与 stderr 应并发读取，避免一个满管道阻塞另一条流；发送完输入后显式关闭 stdin，向子进程传递 EOF。取出 operation outcome 后，释放端点，再等待 settlement。[session 示例](../examples/managed_session.rs)展示了使用不绑定 runtime 的 `qubit-io` trait 完成这套流程。

调用方提前丢弃某个输出端点后，该流会切换为丢弃并继续排空，最终数据可能不完整。session stdin 写入有界内存队列，再由 worker 写入子进程管道。单次写请求最多接受 16 KiB；更大输入应拆成多次写入，部分写入时应继续发送尚未写入的后缀。队列接受数据后 `flush` 立即返回；它不等待 worker 完成管道写入，也不表示子进程已经读取。`BrokenPipe` 是独立 I/O 事实，应与 operation 的主结果分别处理。

每个 session 输出队列最多缓存 64 KiB。共享 stdout/stderr session 预算尚未超限时，队列满会施加背压并保留字节；应并发读取两个流，避免子进程被未读取的管道阻塞。恰好达到预算仍然允许；首次观察到超出预算的字节后才触发输出限制错误，后续字节会以不完整输出方式排空。主动丢弃端点会明确切换该流为丢弃并排空。

### 显式移交文件资源

`CommandResourceRunOptions` 将 `File` 句柄移交给受管任务。stdin 文件从当前游标处开始读取，库不会隐式 seek。stdout 和 stderr sink 都必须明确选择 `FileSinkPolicy::Preserve` 或 `FileSinkPolicy::Truncate`。只有命令容量和资源预留成功后才会执行截断；截断属于可观察副作用。文件冲突按已打开句柄身份判断，因此相同路径既不是资源租约，也不是授权凭证。详见[owned 文件示例](../examples/managed_file.rs)。

如果 operation 使用的文件位于应用临时目录中，应先等 settlement 确认文件已释放，再删除目录。资源释放后，目录清理仍由应用负责。

### 提交路径与类型化等待失败

等待式提交首次执行时会捕获父进程目录，managed stdin 和 tee 的相对路径以此为基准；准入重试和 manager Busy 重试会沿用同一基准。子进程工作目录单独选择，command override 优先于 runner 默认值。若需要以新的 cwd 作为相对路径基准，请传绝对路径或创建新的提交。Windows drive-relative 路径保留平台语义。请求快照中的兼容字段 `environment` 为空；子进程仍在启动时继承环境，并应用显式清空、删除和覆盖设置。

资源准备先检查互斥的 I/O 配置，再登记 owned 句柄。随后 runner 打开命令路径输入，并将最终句柄与已登记资源及配置的输出路径校验。最终启动授权通过后，commit 才打开输出 tee 路径、校验其最终句柄身份、先截断 stdout 再截断 stderr，并在 spawn 前附接 stdin。owned stdin 不能和命令的文件或字节 stdin 并用；请选择一种输入来源。session stdin 不能和文件 stdin 并用，但仍支持相应的字节前缀。如果命令路径 stdin 缺失，失败可能发生在 owned stdout 已登记之后；由于 operation 已受理，调用方应通过 settlement 观察释放，已登记的 stdout 句柄不会在 submit failure 中返还。接纳前的拒绝会在 submit failure 中返还原资源输入。tee 路径可能在后续 commit 错误前已创建；若某个 sink 截断后才失败，较早处理的 sink 可能已改变。

resource-backed 路径冲突在预检和最终句柄校验时统一归类为 `FilePreparationFailed`，阶段为 `Validation`、source kind 为 `InvalidInput`；stdin/stdout 冲突方向为 `Stdout`，stdin/stderr 与 stdout/stderr 冲突方向为 `Stderr`。例如，共享资源字节上限为 10、已有 reservation 使用 8、新资源请求估算为 3 时，提交会立即在 submit failure 中返回 `CapacityFailure::InputBytesExceeded`，并通过失败中的 resource options 返还原文件句柄。四个资源等待入口——同步根入口、同步 scoped 入口、异步根入口和异步 scoped 入口——都会重试容量已满和 manager `Busy`；输入字节预算超限在同步与异步路径中都不会重试。

路径 stdin 的打开失败或非普通文件同样归类为 `FilePreparationFailed`，方向为 `Stdin`。tee 校验失败的阶段为 `Validation`，方向为 `Stdout` 或 `Stderr`，实际 `set_len` 截断失败则使用 `Truncation` 和对应方向。可用的原始 I/O source 保留在 `CommandErrorReason::FilePreparationFailed` 中。需读取资源登记时保留的 manager 分类时，调用 `CommandError::resource_registration_error_kind()`。曾按 `OpenInputFailed` 或 `OpenOutputFailed` 匹配 resource-backed 准备失败的调用方，应改查 `FilePreparationFailed`，并读取阶段、方向及 source。普通路径型 legacy 错误保持原分类。

进程启动前已接受的停止会通过 operation handle 返回 `OperationOutcome::Stopped`；等待 settlement 后，可在具体 command handle 上调用 `take_stop_diagnostic()` 取得可选诊断。收集型 `run_managed*` 入口仍按既有映射返回 `CommandError`。对单个 operation 发出的 stop 只影响该 operation。若要停止多个运行，可给它们传入同一个 `CommandCancellation` 的 clone，再由应用调用共享 token 的 `cancel()`。每次运行首次接受的停止原因会保持为主原因，后续 stop 信号不会替换它。

正常情况下，reaper 接纳清理 owner，并在实际清理完成后释放。共享队列有界：队列满时 handoff 会退避后重试，不会把队列满误判为服务断连。若 reaper 首次启动失败，或已运行的 pool 断连且仅有的一次替换尝试也失败，backend 会保留清理 owner，并先发布已选定的 operation outcome，再由当前有界执行 worker 执行本地清理。因此 outcome 可能先于本地清理完成，settlement 仍可能 pending。已被 executor recovery 接纳的 owner 由其有界 recovery worker 推进。recovery store 已满（`CapacityExceeded`）时，当前 execution worker 保留 owner，退避后重试 handoff。store 不可用（`StoreUnavailable`）时，该 execution worker 会在发布已选定的 outcome 后执行本地清理。任一清理 worker 都可能在等待操作系统完成真实清理时持续占用。只有真实清理完成后才发布 release；lease 会保留到上游 settlement 完成。继续观察 settlement 或 shutdown，确认资源释放状态。

带 scope 的容量等待观察到 scope stop 时返回 `AdmissionError::Stopped`，deadline 到期时返回 `CapacityFailure::DeadlineExpired`。waiter 注册后若 executor 关闭，该等待以 `Capacity(Closed)` 结束；同一次等待判断按 deadline、scope stop、关闭的顺序处理同时可见的状态。`CommandSubmitFailureReason::Wait(CommandSubmitWaitFailure)` 区分 `WaiterLimit` 与 `Timer(RetryTimerFailure)`。计时器启动失败和队列满发生在接收请求前；`Disconnected` 也可能在请求已成功入队后因 timer worker 退出而发生。无论哪种情况，submit failure 都会保留原 runner、command 和 options，包括 owned 文件输入。`max_waiters` 同时覆盖本地容量等待和 manager `Busy` 等待。穷举匹配提交失败原因时，需处理该分支。

### 关闭 executor 时继续观察

`CommandExecutor::request_shutdown` 会停止该 executor 接收新任务，并返回可持续观察的 shutdown handle。使用 `wait_for(Duration::ZERO)` 获取即时快照。若返回 `ShutdownWait::Pending`，这不是失败；保留同一个 handle，继续调用 `wait` 或带期限的 `wait_for`。不要按等待时间或固定 sleep 推断资源已释放。[shutdown 示例](../examples/managed_shutdown.rs)先写入数据并读到子进程回传内容，确认子进程已实际运行；stdin 仍保持开放时观察 `Pending`，接着关闭 stdin、释放端点，再继续观察 shutdown。示例也展示如何处理 `SettlementStatus::RecoveryRequired`。

释放最后一个 `CommandExecutor` clone 会关闭其本地 scheduler 的新任务接纳，并让已接纳工作在后台排空。Drop 不会等待，也不能证明 operation 已结算或恢复工作已完成。需要确认 settlement 时应保留 operation handle 或 observer；需要可观察的关闭完成状态时使用显式 shutdown。

Windows 上的 helper cancellation 限制仍然适用：取消请求成功并不证明 helper 已停止，runner 也不承诺整个调用有硬墙钟返回期限。参阅 [Windows 取消状态](windows-cancellation-status.zh_CN.md)。

### 可运行示例

在仓库根目录运行 `cargo run --features async --example managed_collect`，将示例名替换为 `managed_session`、`managed_shutdown` 或 `managed_file` 即可运行其他流程。这些示例只使用公开 API；session 端点示例需要 `async` feature。迁移现有调用前请阅读 [0.12 迁移指南](migration-0.12.zh_CN.md)。

## 本 crate 解决什么问题

一个外部命令可以划分为四个使用边界：

| 类型 | 职责 |
| --- | --- |
| `Command` | 描述哪个程序接收哪些参数、环境变量、工作目录和 stdin。 |
| `CommandRunner` | 定义如何启动、等待、取消、记录日志和限制进程。 |
| `CommandOutput` | 携带观察到的退出状态、保留的输出、流完整性和耗时。 |
| `CommandError` | 解释准备、执行、采集或成功策略为何没有正常完成。 |

`CommandCancellation` 用于把 runner 接入应用已经拥有的关闭策略。本 crate 刻意不安装全局信号处理器。

## 实战场景：运行仓库检查

目标很明确：运行 `git status --short`，把 stdout 作为 UTF-8 返回；如果可执行文件无法启动或退出状态异常，则保留一个有类型的错误。

### 安装

使用 Rust 1.100.1 或更高版本，在应用中添加：

```toml
[dependencies]
qubit-command = "0.12"
```

### 构造并运行命令

普通命令使用结构化参数。这样参数边界明确，也不会调用 shell：

<!-- doc-example:basic-run:compile -->
```rust
use qubit_command::{Command, CommandRunner};

fn repository_status() -> Result<String, Box<dyn std::error::Error>> {
    let output = CommandRunner::new(std::time::Duration::from_secs(10))
        .run(Command::new("git").args(&["status", "--short"]))?;

    Ok(output.stdout_text()?.to_owned())
}
```

`CommandRunner::new(std::time::Duration::from_secs(10))` 使用调用方传入的十秒超时，把退出码 `0` 视为成功，并在内存中为每个输出流最多保留 1 MiB。`run` 会同步等待命令成功，或返回 `CommandError`。

### 判断输出含义

`stdout()` 和 `stderr()` 返回保留的原始字节。只有确实要求严格 UTF-8 时才使用 `stdout_text()` 或 `stderr_text()`；如果希望把非法字节替换为 `�`，使用 `stdout_lossy_text()` 或 `stderr_lossy_text()`。

以下示例需要 Unix 工具环境，并且系统中有 `printf`：

<!-- doc-example:unix-output:unix -->
```rust
use qubit_command::{Command, CommandRunner};

let output = CommandRunner::new(std::time::Duration::from_secs(10))
    .run(Command::new("printf").arg("hello"))?;

assert_eq!(output.stdout_text()?, "hello");
# Ok::<(), Box<dyn std::error::Error>>(())
```

Windows 上可使用 Windows PowerShell，并通过结构化参数调用：

<!-- doc-example:windows-output:windows -->
```rust
use qubit_command::{Command, CommandRunner};

let output = CommandRunner::new(std::time::Duration::from_secs(10))
    .run(Command::new("powershell").args(&[
        "-NoProfile", "-Command", "[Console]::Write('hello')",
    ]))?;

assert_eq!(output.stdout_text()?, "hello");
# Ok::<(), Box<dyn std::error::Error>>(())
```

严格解码失败时，原始字节仍可通过 `stdout()` 或 `stderr()` 取得。捕获上限也可能在多字节序列中间截断，因此截断与 UTF-8 有效性是两个独立决策。

## 核心工作流

### 优先使用结构化命令

<!-- doc-example:structured-command:compile -->
```rust
use qubit_command::Command;

let command = Command::new("git")
    .args(&["status", "--short"])
    .working_directory("/workspace/project")
    .env("LC_ALL", "C");
# let _ = command;
# Ok::<(), Box<dyn std::error::Error>>(())
```

参数会直接传递给目标程序，不进行 shell 引号处理或变量展开。目标程序仍会按照自己的规则解析选项。如果值可能以 `-` 开头，应遵循目标程序的参数规则，通常是把它放在 `--` 之后。

对于非 UTF-8 的程序名或参数，使用 `new_os`、`arg_os`、`args_os`、`env_os` 或 `sensitive_arg_os`。

### 只在明确需要时使用 shell

下面的脚本使用 Unix shell 语法，需要 Unix 工具环境以及 `sh`、`printf`、`tr`：

<!-- doc-example:unix-shell:unix -->
```rust
use qubit_command::{Command, CommandRunner};

let output = CommandRunner::new(std::time::Duration::from_secs(10))
    .run(Command::shell("printf hello | tr a-z A-Z"))?;
assert_eq!(output.stdout_text()?, "HELLO");
# Ok::<(), Box<dyn std::error::Error>>(())
```

Windows 上 `Command::shell` 使用 `cmd /C`，因此要传入 `cmd` 脚本，不能把 PowerShell 脚本直接交给它。下面的命令输出 `hello`；断言会忽略行尾换行：

<!-- doc-example:windows-shell:windows -->
```rust
use qubit_command::{Command, CommandRunner};

let output = CommandRunner::new(std::time::Duration::from_secs(10))
    .run(Command::shell("echo hello"))?;
assert_eq!(output.stdout_text()?.trim(), "hello");
# Ok::<(), Box<dyn std::error::Error>>(())
```

类 Unix 平台上的 `Command::shell` 执行 `sh -c`，Windows 上执行 `cmd /C`。它生成的脚本参数在诊断中视为不透明 secret。自动整段脚本脱敏仅覆盖该生成形式及识别出的 shell 参数形式；手工构造的 `bash -c`、`powershell -Command` 等脚本不保证整段隐藏。对含敏感内容的脚本参数使用 `sensitive_arg` 或 `sensitive_arg_os`。shell 的展开、重定向和管道由调用方负责，包括输入校验。

### 配置输入与环境

`Command` 可以继承 stdin、使用空 stdin、提供字节或从文件读取；也可以继承环境、添加或覆盖变量、删除变量，或者先清空继承环境再应用显式值：

Unix 工具环境下，可用 `cat` 原样回显 stdin：

<!-- doc-example:unix-stdin:unix -->
```rust
use qubit_command::{Command, CommandRunner};

let output = CommandRunner::new(std::time::Duration::from_secs(10)).run(
    Command::new("cat")
        .stdin_bytes("input\n")
        .env("LANG", "C"),
)?;

assert_eq!(output.stdout_text()?, "input\n");
# Ok::<(), Box<dyn std::error::Error>>(())
```

Windows 上可通过结构化参数调用 Windows PowerShell，使用文本输入输出 API 回显示例文本；此示例不保证二进制字节原样透传。

<!-- doc-example:windows-stdin:windows -->
```rust
use qubit_command::{Command, CommandRunner};

let output = CommandRunner::new(std::time::Duration::from_secs(10)).run(
    Command::new("powershell").args(&[
        "-NoProfile", "-Command", "[Console]::Out.Write([Console]::In.ReadToEnd())",
    ]).stdin_bytes("input\n"),
)?;

assert_eq!(output.stdout_text()?, "input\n");
# Ok::<(), Box<dyn std::error::Error>>(())
```

`stdin_file` 只接受普通文件。目录、FIFO、设备、套接字及其他特殊文件会在启动子进程前被拒绝。

传给 `stdin_file`、`tee_stdout_to_file` 或 `tee_stderr_to_file` 的相对路径，均以
父进程当前工作目录为基准解析。`Command::working_directory` 和
`CommandRunner::working_directory` 只修改子进程的工作目录。若要访问子进程目录下的文件，
请在配置文件路径前显式构造绝对路径：

<!-- doc-example:path-configuration:compile -->
```rust
use qubit_command::Command;

let child_dir = std::env::current_dir()?.join("workspace").join("project");
let input_path = child_dir.join("input.txt");
let command = Command::new("tool")
    .working_directory(&child_dir)
    .stdin_file(input_path);
# let _ = command;
# Ok::<(), Box<dyn std::error::Error>>(())
```

### 定义成功退出码

默认只有退出码 `0` 表示成功。如果工具文档说明另一个状态也代表成功，应明确配置：

<!-- doc-example:success-exit-codes:compile -->
```rust
use qubit_command::{Command, CommandRunner};

let output = CommandRunner::new(std::time::Duration::from_secs(10))
    .success_exit_codes(&[0, 2])
    .run(Command::new("tool"))?;
# let _ = output;
```

不在配置列表中的退出状态会返回 `CommandError`，其 `kind()` 为
`CommandErrorKind::UnexpectedExit`，并保留捕获到的输出。

## 超时与取消

### 超时

`CommandRunner::new(timeout)` 用于设置明确的超时时长；
`CommandRunner::without_timeout()` 则用于禁用超时。以下示例使用十秒超时。
它从子进程启动后开始计时，因此准备和启动耗时不计入该时长。

<!-- doc-example:timeout-configuration:compile -->
```rust
use std::time::Duration;
use qubit_command::{Command, CommandRunner};

let result = CommandRunner::new(std::time::Duration::from_secs(10))
    .run(Command::new("long-running-tool"));
```

`CommandRunner::new(timeout)` 使用调用方传入的超时；`CommandRunner::without_timeout()` 会显式禁用超时。

达到 deadline 后，runner 会尝试终止受管进程树，并返回 `CommandError`，其 `kind()` 为 `CommandErrorKind::TimedOut`；错误可能包含部分输出。如果无法确认进程的最终状态，清理责任会移交出去，因此错误返回时清理可能仍在进行。收尾 I/O 时，如果 helper 的取消请求失败，且在共享确认期限内仍未确认 helper 已结束，runner 不会 join 该 helper，并会记录清理失败。这个确认等待只用于取消失败后的 helper 完成确认，不构成整个调用的硬墙钟期限。对于受管调用，应依据 operation 的 settlement 和实际释放证据，确认资源确已释放后再复用或删除。

只有在明确需要无限等待时才使用 `without_timeout()`。如果配置了取消句柄或总输出预算，即使没有超时，runner 仍会轮询 timer 并管理进程树。

### 使用应用自己的取消策略

创建一个取消句柄，将其 clone 后交给 runner，并从应用已有的关闭策略中调用 `cancel()`：

<!-- doc-example:application-cancellation:compile -->
```rust
use qubit_command::{Command, CommandCancellation, CommandRunOptions, CommandRunner};

let cancellation = CommandCancellation::new();
let runner = CommandRunner::new(std::time::Duration::from_secs(10));
let worker_runner = runner.clone();
let worker_cancellation = cancellation.clone();
let worker = std::thread::spawn(move || {
    worker_runner.run_with(
        Command::new("long-running-tool"),
        CommandRunOptions::new().cancellation(worker_cancellation),
    )
});

// 在应用的关闭或终端信号策略中、worker 运行期间调用：
cancellation.cancel();
let result = worker.join().expect("command worker should not panic");
```

如果在最终启动检查前观察到取消请求，结果是 `kind()` 为
`CancelledBeforeStart` 的 `CommandError`；不会创建或截断 tee 文件，也不会
启动子进程。最终检查是启动线性化点。检查之后观察到的取消属于运行中取消：
runner 会终止受管进程树，`kind()` 为 `Cancelled`，并在可用时保留输出。
句柄是一次性的；多次调用 `cancel()` 不会产生额外效果。

超时、取消和总输出预算监控都使用基于 timer 的轮询；即使只配置总输出预算也如此。调用方线程在 `run()` 中同步阻塞时，timer 仍必须独立推进。Tokio timer 不应依赖只能由同一阻塞线程驱动的 current-thread runtime。

在 Windows 上，`CancelSynchronousIo` 成功只表示取消请求成功，并不能证明 helper 已经
停止。runner 会先发出所有取消请求，再按 stdout、stderr、stdin 的顺序处理 helper。所有失败
请求共用一个 100 ms 确认窗口；不会为每个 helper 重置，也不构成整个调用的硬期限。如果某个
失败请求对应的 helper 未能在该窗口内确认结束，runner 可以跳过 join，并保留该 helper 的
cancellation cleanup failure。取消成功的 helper 会被 join，且该 join 不受此窗口限制。其他
helper 的 join 和整个调用都不保证在 100 ms 窗口内完成。受影响的 helper 可能一直存活到管道
关闭。当前核查状态与证据摘要见[Windows 取消状态](windows-cancellation-status.zh_CN.md)；详细审计记录保留在[RC-002 验证历史](rc-002-verification.md#current-summary)中。

## 有界输出与大输出

默认每个流的上限是 `DEFAULT_MAX_OUTPUT_BYTES_PER_STREAM`，当前为 1 MiB。成功命令的保留输出被截断时，除非关闭该策略，否则会返回 `CommandError`，其 `kind()` 为 `CommandErrorKind::OutputTruncated`。

对于大量日志，保持内存有界，并把每个流 tee 到文件。单流内存保留上限本身不会停止排空或 tee 写入；总输出预算、超时、取消或管道读取失败可能中断收集。tee 写入失败可能在读取继续时使 tee 不完整；tee flush 失败则可能在流已排空后使 tee 不完整：

<!-- doc-example:tee-output:compile -->
```rust
use qubit_command::{Command, CommandRunOptions, CommandRunner};

let output = CommandRunner::new(std::time::Duration::from_secs(10))
    .max_output_bytes(64 * 1024)
    .fail_on_output_truncation(false)
    .run_with(
        Command::new("cargo").arg("test"),
        CommandRunOptions::new()
            .tee_stdout_to_file("stdout.log")
            .tee_stderr_to_file("stderr.log"),
    )?;

if output.stdout_truncated() {
    eprintln!("stdout was truncated in memory; see stdout.log for collected output");
}
# Ok::<(), Box<dyn std::error::Error>>(())
```

`bounded_output(max_bytes)` 会同时设置两个输出流的保留上限，并开启截断失败策略，覆盖此前的截断失败策略设置。`max_stdout_bytes` 和 `max_stderr_bytes` 可以分别配置两个流。这些上限只控制保留在内存中的字节，不会阻止命令继续输出。使用 `max_total_output_bytes(limit)` 可选地设置 stdout 与 stderr 共享的硬上限。超限时会按所选 `ProcessTreePolicy` 停止命令；选择 `DirectChild` 时只停止直接子进程。随后返回 `CommandErrorKind::OutputLimitExceeded`；通过 `CommandErrorReason::OutputLimitExceeded { limit, observed }` 可读取上限及包含哨兵字节的实际观察量。部分捕获字节可通过 `CommandError::captured_output()` 读取；由于不会伪造自然进程状态，`CommandError::output()` 保持为 `None`。`without_total_output_limit()` 会移除硬上限。`unbounded_output()` 会移除两个流各自的保留上限并关闭截断失败策略，但不会移除已配置的总输出预算。总输出预算限制观察到的字节数，不是墙钟硬期限，也不限制准备、spawn 或任意文件系统操作。

`bounded_output(max_bytes)` 和 `unbounded_output()` 都会覆盖更早调用的 `fail_on_output_truncation(...)` 设置，因此调用顺序会影响结果。`max_*_bytes` 方法只修改保留上限。例如，`unbounded_output().max_output_bytes(1024)` 仍接受截断；最后追加 `.fail_on_output_truncation(true)` 会改为拒绝截断。反过来，`fail_on_output_truncation(false).bounded_output(1024)` 会重新开启拒绝策略。这些单流设置不会修改 stdout 与 stderr 共享的总输出预算。

例如，可分别检查预算超限分类和部分捕获内容，而普通输出对象不会存在：

<!-- doc-example:total-output-budget:no_run -->
```rust,no_run
use qubit_command::{Command, CommandErrorKind, CommandRunner};

let result = CommandRunner::without_timeout()
    .max_total_output_bytes(1024)
    .run(Command::new("tool"));

if let Err(error) = result
    && error.kind() == CommandErrorKind::OutputLimitExceeded
{
    assert!(error.output().is_none());
    if let Some(captured) = error.captured_output() {
        eprintln!("保留了 {} 字节 stdout", captured.stdout().len());
    }
}
```

超时、取消、非预期退出和输出截断错误都可能通过 `CommandError::output()` 暴露 `CommandOutput`，也可以通过 `CommandError::into_output()` 将其取出。对于超时和取消，请先检查 `stdout_complete()` 与 `stderr_complete()`，再判断保留字节是否代表完整流。

若要将捕获字节移为独立值，可使用 `CommandError::into_captured_output()`；这也适用于 `output()` 为 `None` 的输出预算错误。两个输出载体同时存在时，该方法优先选择保留的 `CommandOutput`，并保留流完整性和截断标记。方法会移动缓冲区而不克隆它们，同时消费错误及其诊断信息，因此请先读取仍需要的错误原因或清理详情。捕获字节是原始进程输出，可能含有敏感数据，请妥善处理。

tee 路径必须是普通文件。runner 会在截断任何 tee 文件前检查 stdin/tee 以及 stdout tee/stderr tee 之间的冲突。这些检查旨在减少破坏性冲突，但文件准备不是事务：

1. 路径验证和文件身份检查旨在避免冲突文件被截断，但不保证所有失败都没有文件副作用。
2. commit 先打开 stdout，再打开 stderr。若打开 stderr 失败，原本不存在的 stdout 路径可能已经创建为空文件。
3. 两个句柄通过身份检查后，commit 先截断 stdout，再截断 stderr。若截断 stderr 失败，stdout 可能已为空，而 stderr 保留旧字节；子进程尚未启动。
4. 文件提交后若 spawn 失败，不会恢复 tee 文件原有内容。
5. 若要保留旧日志，每次运行使用独立路径，并由应用在成功后决定如何归档或替换。库不承诺原子替换。

每次运行都会截断并替换 tee 文件，不会追加。复制 `CommandRunOptions` 会复制已配置的路径；如果并发运行需要分别保留日志，必须使用不同路径。未启动子进程不等于没有 tee 文件副作用。

## 诊断与脱敏

Runner 日志、`CommandError::command()` 和 `Command` 的 debug 输出会遮盖显式标记的敏感结构化参数、显式环境变量覆盖、已配置路径，以及 `Command::shell` 生成的整段脚本。自动整段脚本脱敏对解释器的覆盖有限；一般参数启发式可能遮盖其他脚本的部分内容，但不保证隐藏完整脚本。对于客户文件路径等位置参数，以及手工构造的解释器脚本，使用 `sensitive_arg` 或 `sensitive_arg_os`：

<!-- doc-example:sensitive-argument:compile -->
```rust
use qubit_command::Command;

let command = Command::new("uploader")
    .arg("--file")
    .sensitive_arg("customer-report.csv");

let powershell = Command::new("powershell")
    .arg("-Command")
    .sensitive_arg("Write-Output 'customer-script-marker'");
```

原值会不变地传给子进程，诊断渲染时则显示掩码。`CommandRunner::new(std::time::Duration::from_secs(10))` 会取得进程级默认脱敏策略的快照。如果要构造 runner 专用策略，可以通过 `diagnostic_redaction_policy` 注入完整不可变策略；策略类型属于 `qubit-redact`，因此应用构造它时必须直接依赖该 crate。

`allow_exact` 和 `allow_suffix` 规则可能让值出现在诊断中，应先审阅其确切披露边界。`CommandOutput` 的 debug 输出会遮盖捕获流，只展示元数据；显式字节访问器和 tee 文件仍是原始进程输出。

生命周期记录使用 `debug` 级别。`disable_logging(true)` 会抑制这些记录；无法通过 `CommandError` 返回的清理失败仍可能以 `error` 级别记录。

## 错误与诊断

`CommandError` 是字段私有的稳定容器。使用 `kind()` 做可前向兼容的分类，只有
需要详细字段时才读取 `reason()`；不要匹配其存储布局。重要类别包括：

`CommandError` 的 Display/Debug、`CommandErrorReason` 的 Debug 和清理失败的 Debug
会为 I/O source 使用受控摘要：错误 kind，以及可用时的原始 OS 错误编号；时间 source
详情会省略。这些摘要不会格式化任意 source 文本。原始 source 对象仍可通过错误接口访问，
其中可能包含未经筛选的文本；显式格式化完整错误链由调用方负责。

| 类别 | 示例 | 下一步诊断 |
| --- | --- | --- |
| 准备 | 路径型 legacy 错误：`OpenInputFailed`、`NonRegularInputFile`。resource-backed 错误：`FilePreparationFailed`；路径冲突使用 `Validation` 和 `InvalidInput` | 检查 `reason()` 中的阶段、方向和 source。stdin/stdout 冲突方向为 `Stdout`，stdin/stderr 与 stdout/stderr 冲突方向为 `Stderr`。另检查路径、文件类型及输入/输出身份。 |
| 进程控制 | `SpawnFailed`、`WaitFailed` | 检查可执行文件、权限、平台进程控制能力和源 I/O 错误。 |
| 流 I/O | `ReadOutputFailed`、`WriteInputFailed`、`OpenOutputFailed`、`WriteOutputFailed` | 检查对应流、文件访问权限以及错误附带的保留输出。 |
| 时间 | `TimeFailed` | 检查 timer 与 clock 是否使用有效的单调时间域，并能在调用方阻塞时推进。 |
| 输出预算 | `OutputLimitExceeded` | 先通过 `reason()` 检查 `limit` 和包含哨兵字节的 `observed`，再从 `captured_output()` 读取字节并检查完整性、截断标志。`output()` 为 `None` 不代表没有保留字节。参见[有界输出与大输出](#有界输出与大输出)。 |
| 策略结果 | `UnexpectedExit`、`OutputTruncated`、`TimedOut`、`Cancelled`、`CancelledBeforeStart` | 检查状态、配置策略、保留输出和流完整性标志。 |

runner 会在等待子进程及子进程退出后的继承输出管道时轮询 stdout/stderr reader。若读取失败先于
其他终态被观察到，runner 会停止子进程；成功终止后，所选流的 `ReadOutputFailed` 作为主输出错误返回。
同一流中更早发生的 tee 写入失败按 collector 现有顺序优先；peer stream 的错误记录在 cleanup failures，
两侧已捕获的部分字节都会保留。若终止失败，进程控制错误仍是主错误，reader 错误保留为清理信息。
预算、子进程等待、取消、超时和时钟事件在已选定后保留原有优先级。managed 执行按所选
`ProcessTreePolicy` 处理：默认 `Managed` 管理进程树，显式 `DirectChild` 只停止直接子进程。
旧 `run`/`run_with` 在未配置 timeout、cancellation 和总输出预算时使用自适应 1–10 ms 间隔轮询；仅配置 cancellation 或总输出预算时使用固定 10 ms 间隔，有 timeout 时则按剩余 timeout 与自适应间隔中的较短者等待。配置 timeout、cancellation 或总输出预算时会尝试管理进程树。否则只停止直接子进程。reader 故障本身不会为旧入口启用进程树管理。读取错误先于
deadline 被观察到时，结果可能从原先的 `TimedOut` 变为 `ReadOutputFailed`；依赖错误类别重试的
调用方应同时考虑输出不完整。进程终止和普通文件 I/O 不属于硬截止时间保证。使用部分输出时，
应同时检查主错误、清理失败和流完整性标志。
`rs-mime` 的 `SystemMimeCommandExecutor` 等下游适配器应继续透传 `ReadOutputFailed`，不能把其中的部分输出当成业务数据解析。

处理带输出的策略错误时，可以这样检查：

<!-- doc-example:policy-error:compile -->
```rust
use qubit_command::{Command, CommandErrorKind, CommandRunner};

match CommandRunner::new(std::time::Duration::from_secs(10)).run(Command::new("tool")) {
    Ok(output) => println!("{}", output.stdout_lossy_text()),
    Err(error) => {
        eprintln!("{}", error);
        if let Some(output) = error.output() {
            eprintln!("stdout complete: {}", output.stdout_complete());
            eprintln!("stderr complete: {}", output.stderr_complete());
        }
        if error.kind() == CommandErrorKind::TimedOut {
            eprintln!("the process exceeded its timeout");
        }
        if !error.cleanup_failures().is_empty() {
            eprintln!("保留了 {} 个清理失败", error.cleanup_failures().len());
        }
    }
}
```

## 0.8 的错误与清理策略

一旦确认超时、取消、等待错误或时钟错误，`CommandError::kind()` 就保留该主原因。
随后发生的进程终止和 I/O 清理失败由 `cleanup_failures()` 提供；收尾阶段的时钟错误
使用 `CommandCleanupFailure::Time` 表达。能够可靠组装的部分输出会移入主错误，
无法确认的退出状态或耗时不会用虚构值代替。

启动失败也会显式清理已取得的资源。当两次终止请求均失败且无法确认子进程状态时，
runner 会返回失败证据，不再进入无界等待。子进程此时可能仍在运行；这项约束不等于
对任意操作系统或文件系统调用提供硬超时。旧错误变体的替代方式见
[0.8 迁移说明](migration-0.8.md)。

## 排障

### 找不到命令

`SpawnFailed` 表示操作系统无法启动请求的程序。确认程序名或路径、进程环境和工作目录；如果可执行文件路径不是有效 UTF-8，使用 `Command::new_os`。

### 命令退出状态异常

检查 `error.kind() == CommandErrorKind::UnexpectedExit`，再读取
`error.exit_code()`、`error.reason()`、stdout 和 stderr，判断该状态对当前业务
是否确实代表成功。不要静默地把所有非零退出码当成成功。

### 命令超时或被取消

可以使用保留输出诊断，但必须检查两个完整性标志。即使清理已经返回，后代进程或阻塞 I/O 仍可能导致流不完整。

### 输出被截断

保持有界设置并使用 tee 文件保留超出内存上限的输出，或提高流上限。单流内存保留上限本身不会停止排空或 tee 写入；但总输出预算、超时、取消或管道读取失败可能中断收集。tee 写入失败可能在读取继续时使 tee 不完整；tee flush 失败则可能在流已排空后使 tee 不完整。只有业务明确接受内存中的部分输出时，才关闭截断失败策略。不要对不可信或开放式命令使用 `unbounded_output()`。

### 文本解码失败

二进制输出使用原始 `stdout()`/`stderr()`，或使用严格访问器后由调用方选择其他 codec。如果允许替换字符，使用有损访问器。截断可能切断有效 UTF-8 序列。

### 文件配置被拒绝

确认 stdin 和 tee 路径都是普通文件，不是目录或特殊文件；同时确认任意两个配置路径都不指向同一文件。这些检查发生在子进程启动前，也发生在 tee 文件截断前。

### 诊断信息过多或过少

对调用方已知的 secret 使用 `sensitive_arg`，并仔细审阅脱敏放行规则。显式输出访问器和 tee 文件包含原始进程输出；诊断脱敏不会过滤这些数据。

## 限制与最佳实践

- 优先使用带显式参数的 `Command::new`。只有 shell 行为本身是需求时才使用 `Command::shell`。
- 为命令配置合适的超时；除非命令行为确实要求改变，否则保留有界输出捕获。
- 把超时和取消输出视为可能不完整。
- 大日志使用 tee 文件，不要轻易使用无界内存捕获。
- 将 stdin 和 tee 路径配置为互不相同的普通文件。
- 从应用已有的关闭策略配置取消；本 crate 不安装全局信号处理器。
- 启用超时、取消或总输出预算时，选择能独立于同步调用方持续推进的 timer 后端。
- 即使诊断已脱敏，也要把捕获输出和 tee 文件当作不可信的进程数据处理。

## 相关资源

- [中文 README](../README.zh_CN.md)
- [English README](../README.md)
- [English user guide](user_guide.md)
- [API 文档](https://docs.rs/qubit-command)
- [命令 runner 的 I/O 生命周期设计](design.md)
