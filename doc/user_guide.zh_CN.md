# Qubit FS 用户手册

[English](user_guide.md) | 简体中文

本手册针对 `qubit-fs` `^0.6`、Rust 1.100.1 及以上版本。读者是通过已配置文件系统发布报告，
并需要在写入、复制或取消未正常完成时保留恢复信息的 Rust 应用开发者。

## 手册目标与读者

适合阅读本手册的场景包括：

1. 业务逻辑只通过 `FileSystem` 或 `AsyncFileSystem` 读写，而不嵌入 provider SDK 细节；
2. 读取、列举和复制都使用明确的选项与资源上限；
3. 部分写入、复制或取消后，需要保留类型化的发布与清理事实；以及
4. 根据这些事实选择重试、cleanup 或只读核查，而不是仅凭错误种类推断安全性。

本手册覆盖 `qubit_fs` 公共 API 及面向应用的恢复模式，不替代 provider 指南，也不对
公共 API 与测试无法证明的行为作出承诺。

## 概念模型

`FileSystem` 和 `AsyncFileSystem` 是应用使用的具体门面。存储提供者通过 `qubit_fs::spi`
实现后端；发现、配置和凭据接入由 `qubit-fs-registry` 负责。核心库不附带后端，也不依赖异步
运行时。`qubit-fs-local` 提供同步的本机文件系统，可配置为整个主机命名空间或指定根目录。

`FileSystemProperties` 保存身份、有效能力、限制、路径约束和符号链接策略的不可变快照，
读取快照不执行 I/O。registry 解析成功只代表静态约束合法，不能证明资源存在或后续 I/O 必然成功。

| 概念 | 含义 |
| --- | --- |
| `Path` | 某个已配置文件系统中的逻辑名称；层级路径和对象键有不同语义。 |
| `Uri` | 结合文件系统上下文解释的规范位置；允许仅含用户名的 authority，拒绝密码、敏感查询字段和 fragment。 |
| `ConnectionUri` | 可携带凭据的配置入口；`Display` 和 `Debug` 会脱敏。 |
| 发布 | 请求写入的目标数据是否已经可见。 |
| 清理 | 暂存或源资源是否已经释放；清理完成不代表目标已回滚。 |
| 恢复句柄 | 仍需处理的会话所有权；没有句柄不代表没有副作用。 |

## 实战场景：写入并读取本地报告

假设批处理任务向已配置的存储写入状态报告，在字节上限内读回，并通过列举确认条目可见。
成功标准包括：

- 业务逻辑只使用公共门面与逻辑路径；
- 读取遵守显式字节上限，而不是按整对象无界分配；
- 列举以增量方式观察到已发布条目；以及
- 若后续发布失败，应用可以先检查保留的事实，再决定重试或 cleanup。

下文从最小安装与配置开始，依次说明本地报告路径、复制与异步恢复、错误决策和运行限制。

## 安装与最小配置

2026-11-24 查询 crates.io 公开索引时，`qubit-fs` 最高版本为 0.3，尚无
^0.6 发布版本。请在 `rs-fs` 同级创建独立 Cargo 项目（例如 `report-app`），
使用下方标记的源码依赖。将[README 完整示例](../README.zh_CN.md#快速开始)
复制到 `report-app/src/main.rs`，然后运行
`cargo run --manifest-path ../report-app/Cargo.toml`，预期输出 `report ready`。

<!-- dependencies: quick-start -->
```toml
[dependencies]
qubit-fs = { version = "^0.6", path = "../rs-fs" }
qubit-fs-local = { path = "../rs-fs-local" }
tempfile = "3"
```

<!-- dependencies: quick-start-async -->
```toml
[dependencies]
qubit-fs = { version = "^0.6", path = "../rs-fs", features = ["async"] }
```

<!-- release-status: quick-start -->
```toml
[release]
core_status = "not-published"
checked = "2026-11-24"
```

默认 feature 集为空，只提供同步 API。需要异步 API 时，在上方同一个源码依赖中开启
`async` feature；执行器由应用选择，库不要求 Tokio。已发布的 0.11 local adapter
尚未验证与 `qubit-fs` ^0.6 的兼容性；兼容发布版本可用前，请使用与 ^0.6 源码一同构建的 provider。

## 核心工作流

### 列举范围与有界读取

列举层级目录或平面键前缀时，传入 `ListScope::Path(path)`；列举整个已配置的平面
命名空间时，传入 `ListScope::Namespace`。层级文件系统拒绝 Namespace，列举其根目录
应使用 `ListScope::Path(Path::root())`。`Path` 仍拒绝空字符串。Namespace 不会扩大
配置的文件系统边界，也不能用来打开、查询属性或写入资源。

层级列举以 `/root` 为根、过滤器为 `ListFilter::Subtree("nested")` 时，会选择
`/root/nested` 及其后代，例如更深的 `/root/nested/child/report.txt`；即使
`recursive` 为 false，该过滤范围也不会缩窄。无过滤器时，`recursive = false` 只返回
直接子项；`max_depth` 限制相对 `/root` 的后代深度。提供者也可能返回列举根自身。
应用递归列举返回的目录时，应跳过路径等于本次列举根的条目。

平面键的 `LiteralPrefix` 相对于所选范围匹配。例如根为 `folder/`、过滤器为 `a`
时匹配 `folder/a` 和 `folder/ab`；根为 `folder` 时还会匹配 `folderish`。
匹配过程不补分隔符，也不规范化键文本。Namespace 的过滤器匹配完整逻辑键。
打开流之前，会按 provider 的路径文本上限检查根与过滤器合并后的长度。

`Path::child` 和 `Path::join` 保留字面对象键文本。层级根 `/` 追加 `x` 得到 `/x`；
文本为 `/` 的字面对象键路径追加 `x` 得到 `//x`。追加不会重新解析或规范化 provider 文本。
若代码依赖过去对单斜线字面键采用的根特例，应直接构造所需的完整键。

列举 deadline 从目录流构造完成时开始计算，每次调用 provider 前后都会检查。
到期后收到的成功条目或 EOF 会被拒绝；实际 provider 错误保留原类型和错误链。
这是一种协作式预算，不能中断永久 Pending 的 future。只构造再丢弃未经 poll 的
next-entry future，不会改变流状态。

如果丢弃已经 poll 过的 `next_entry_async()` future，目录流会进入 `Failed`：提供者可能已
经前进。此后继续读取会返回 `InvalidState`，不会再次调用提供者。要继续列举，需重新打开
流；但重新列举没有快照保证，也不保证顺序稳定或结果不重复。应用应记录已处理进度，并按
自身业务需要去重或对账。

`read_prefix` 只打开一次 reader，不额外 stat，消费字节数不超过前缀上限。
只有 `RangeRead` 为 **Guaranteed**、未请求 checksum、前缀长度为正，且范围可表示
并符合 provider 上限时，才会自动添加或收紧 range；原始选项总是先校验。
Conditional 或不支持范围读取的 provider 仍可顺序读取前缀。BestEffort checksum
保留原请求；Required checksum 会返回 `RequirementNotMet`，因为仅读取前缀不能确认
完整校验。需要该保证时使用完整的 `read_all`。返回和消费上限不等于网络预取量保证。

异步 `read_all` 和 `read_prefix` 即使在 provider 持续就绪时也会周期性让出执行权，为执行器调度
其他任务和处理取消提供机会。这不限制 provider 单次 poll 的耗时，也不保证任务执行顺序；取消
不能中断正在运行的 provider poll。字节上限约束结果大小，不约束耗时。

观测型聚合读取会包裹实际 SPI 调用。本地校验 path、选项、range、能力和哨兵容量通过后，facade
调用 `before_io(Open)`，并在首次实际 poll 时报告 `Started`，再报告 SPI open future 的 `Pending` 或 `Ready`。
open `Ready` 事件之后才校验返回的 reader envelope。每次读取也会报告 SPI read future 的 poll 状态；只有 future 返回 `Ready` 后才通知
成功字节数，包括 EOF 的零字节和用于检测超限的额外哨兵字节。本地校验失败不会产生 provider poll
或回调，公平性让出也不是 I/O 事件。丢弃 Pending future 不会合成 `Ready`。

返回值是 `PrefixReadOutcome`：用 `bytes()` 借用数据，或用 `into_bytes()` 接管数据；
并可检查 `info()`、`options()`、`max_bytes()` 和 `termination()`。`LimitReached` 只表示
已消费上限且没有继续探测，不证明流已结束；只有 `StreamEnded` 表示在上限前观察到 EOF。

### 写入并读取一份报告

把以下代码保存到 `src/main.rs`，执行 `cargo run`。它在独立的临时根目录内写入报告，读取时
最多接收 1024 字节，最后输出 `report ready`。`tempfile` 仅用于示例目录；实际应用应使用
配置好的已有根目录，并按工作负载设置资源预算。

<!-- example: quick-start -->
```rust
// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Demonstrates basic operations on a rooted local filesystem.

use qubit_fs::Path;
use qubit_fs::copy::CopyExecutionRoute;
use qubit_fs::copy::CopyOptions;
use qubit_fs::directory::ListScope;
use qubit_fs::read::PrefixReadTermination;
use qubit_fs::read::ReadOptions;
use qubit_fs::write::WriteOptions;
use qubit_fs_local::LocalFileSystems;
use qubit_fs_local::LocalResourcePolicy;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let policy = LocalResourcePolicy::standard();
    let filesystem = LocalFileSystems::rooted(directory.path(), policy)?;
    let path = Path::parse("/report.txt")?;
    filesystem.write_all(&path, b"report ready", WriteOptions::default())?;
    let bytes = filesystem.read_all(&path, ReadOptions::default(), 1024)?;
    assert_eq!(b"report ready", bytes.as_slice());
    let prefix = filesystem.read_prefix(&path, ReadOptions::default(), 6)?;
    assert_eq!(prefix.bytes(), b"report");
    assert_eq!(prefix.termination(), PrefixReadTermination::LimitReached);
    let target = Path::parse("/report-copy.txt")?;
    let assessment = filesystem.assess_copy(&path, &target, &CopyOptions::default())?;
    assert_eq!(assessment.route(), CopyExecutionRoute::ProviderThenStream);
    assert_eq!(assessment.fallback_rejection(), None);
    let scope = ListScope::Path(Path::root());
    let mut entries = filesystem.list(&scope, Default::default())?;
    assert_eq!(entries.next_entry()?.expect("published report").path, path);
    assert!(entries.next_entry()?.is_none());
    println!("{}", String::from_utf8(bytes)?);
    Ok(())
}
```

`WriteOptions::default()` 会替换同名目标。若要拒绝已有目标，请配置 `CreateNew` 并将选项传给
`write_all`：

```rust
use qubit_fs::write::WriteDisposition;
use qubit_fs::write::WriteOptions;

let options = WriteOptions::default().with_disposition(WriteDisposition::CreateNew);
filesystem.write_all(&path, b"report ready", options)?;
```

`CreateNew` 会拒绝已有目标，但不保证原子性或持久性。业务依赖这些保证时，应显式提出要求并检查
写入 outcome。不要先检查目标是否存在再写入，因为两步之间存在竞争窗口。

逻辑路径 `/report.txt` 位于所配置的根目录内，不是主机的 `/report.txt`。如果输入来自本机
路径 API，应使用 `qubit-fs-local` 的 `host_path_to_logical` 转换，不能直接把任意操作系统
路径文本当作逻辑路径解析。

较大数据应使用 `open_reader` 或 `open_writer` 分块传输。`read_all` 必须设置字节上限，
范围读取按选中范围而非完整 metadata 长度计算；`read_prefix` 限制返回的前缀。
writer 必须显式提交，flush 成功本身不代表已经发布。

## 进阶用法

### 复制报告并保留恢复责任

执行复制前可调用 `assess_copy` 查看基于 provider 快照、不会产生 I/O 的路由判断。返回路由
可能是 `ProviderThenStream`、`ProviderOnly` 或 `StreamOnly`，并在流式 fallback 不适用时
给出第一个 `FallbackRejection`。评估按路径、选项与能力、同路径的顺序检查；零条目预算返回
`ResourceLimitExceeded`。评估不会检查动态执行期限。后续真正复制仍可能失败或进入不确定状态。

下面的应用辅助函数复制一份已完成的报告。失败时返回原始 `CopyFailure`，保留发布状态、
部分统计和可能存在的 writer；abort 失败另存为 `cleanup_error`。调用方应持续持有恢复对象，
直到完成核查或清理决策。函数不会自动重新执行复制。失败中的发布状态是操作失败时的快照；
`cleanup_outcome` 记录之后 abort 的结果，不会改写该快照。对于 rejected writer，abort 结果只
说明隔离会话的清理情况，不代表 provider 返回的未经验证身份。

元数据保留策略为当前操作选择 provider 定义的类别，不保证复制全部
`FileMetadata` 字段。请查阅 provider 对 copy 或 persist 的说明，了解必需保留、尽力保留和排除的字段，
以及平台和资源类型限制。业务依赖某个字段时，应检查目标上的实际值。`CopyOutcome` 中的 metadata 值是
provider 声明已完成所请求类别；门面只检查该声明与请求的类别是否一致，不逐字段检查目标。
`PersistOptions` 同样只是请求，`PersistOutcome` 不提供逐字段证明。类别含义和 local copy 映射见
[provider 指南](provider_guide.zh_CN.md#元数据保留)。不能仅依据策略名称或字段不匹配就自动重试或删除已发布目标；
应先核对操作的发布事实。

<!-- example: sync-recovery -->
```rust
use qubit_fs::FileSystem;
use qubit_fs::Path;
use qubit_fs::copy::CopyFailure;
use qubit_fs::copy::CopyOptions;
use qubit_fs::copy::CopyOutcome;
use qubit_fs::error::FsError;
use qubit_fs::write::WriteAbortOutcome;
use qubit_fs::write::WriterRecovery;

/// Retains a copy failure and any error from aborting its writer.
#[must_use = "inspect the copy failure and recovery cleanup state"]
#[derive(Debug)]
pub struct CopyRecovery {
    /// The copy failure, including its publication and recovery state.
    pub failure: CopyFailure,
    /// An error returned while aborting the retained writer, if any.
    pub cleanup_error: Option<FsError>,
    /// The provider's confirmed result after cleanup, if cleanup succeeded.
    pub cleanup_outcome: Option<WriteAbortOutcome>,
}

/// Copies a file and retains recovery details when the operation fails.
///
/// If a writer remains available after failure, this function attempts to
/// abort it. Aborting does not guarantee that the target was rolled back.
pub fn copy_report(filesystem: &FileSystem, source: &Path, target: &Path) -> Result<CopyOutcome, CopyRecovery> {
    match filesystem.copy(source, target, CopyOptions::default()) {
        Ok(outcome) => Ok(outcome),
        Err(mut failure) => {
            // Abort handles the retained session; it does not promise target rollback.
            let cleanup = match failure.recovery_mut() {
                Some(WriterRecovery::Opened(writer)) => Some(writer.abort()),
                Some(WriterRecovery::Rejected(writer)) => Some(writer.abort()),
                None => None,
            };
            let (cleanup_outcome, cleanup_error) = match cleanup {
                Some(Ok(outcome)) => (Some(outcome), None),
                Some(Err(error)) => (None, Some(error)),
                None => (None, None),
            };
            // Preserve the publication facts and writer even when cleanup fails.
            Err(CopyRecovery {
                failure,
                cleanup_error,
                cleanup_outcome,
            })
        }
    }
}
```

复制成功后，可通过 `filesystem.list(&ListScope::Path(Path::root()), ListOptions::default())`
获取包含该文件的目录流，并在有界循环内调用 `next_entry()`；`ListOptions` 从
`qubit_fs::directory` 导入。条目逐步返回，后续读取可能失败，应先记录当前条目的处理进度。
目录流不是原子快照。

层级子树过滤使用 `ListFilter::Subtree`。平面对象键使用
`ListOptions::object_keys().with_filter(Some(ListFilter::LiteralPrefix(...)))` 按原始文本匹配，
不解码或规范化键。只有使用 `ListScope::Path` 时才要求非空根；`ListScope::Namespace` 没有
路径根，过滤器直接匹配完整逻辑键。下方完整异步示例使用 `Namespace`。提供者无法忠实表达
请求时可以拒绝。

### 异步写入与取消

`begin_write_all` 消费 `Vec<u8>`，返回持有文件系统 clone、路径、选项和数据的 operation。
借用数据需显式 `to_vec()`；需要分块传输时，直接管理 `AsyncFileWriter` 生命周期。
旧异步 `write_all` 已删除，没有兼容包装。
确认字节数只统计已完成且成功的写入。失败或取消后，`remaining_bytes()` 返回确认写入之后的后缀，
供检查使用。若发布状态不确定，该后缀本身不能作为安全重试依据；应先完成 provider 专属恢复或核查，
再决定是否重试。成功执行会冻结计数、释放已提交 writer，并释放原始 payload 分配。

下方完整辅助函数接收应用的取消 future。请通过 `cancel` 参数取消写入，并让辅助函数继续
完成恢复；不要在清理期间再丢弃整个辅助函数的 future。operation 位于执行 future 的取消
作用域外。同一次 poll 中执行和取消同时就绪时，优先接收执行结果。

<!-- example: async-recovery -->
```rust
use std::future::Future;
use std::future::poll_fn;
use std::pin::pin;
use std::task::Poll;

use qubit_fs::AsyncFileSystem;
use qubit_fs::Path;
use qubit_fs::directory::ListFilter;
use qubit_fs::directory::ListOptions;
use qubit_fs::directory::ListScope;
use qubit_fs::error::FsError;
use qubit_fs::metadata::WriteOutcome;
use qubit_fs::write::AsyncWriteAllOperation;
use qubit_fs::write::AsyncWriteAllOperationFailure;
use qubit_fs::write::AsyncWriterRecovery;
use qubit_fs::write::WriteAbortOutcome;
use qubit_fs::write::WriteOptions;

/// Retains an asynchronous write operation when cleanup cannot finish.
///
/// This guide type keeps the original operation, primary failure, and cleanup
/// failure together so callers can reconcile publication state before retrying.
#[must_use = "retain the operation and reconcile its publication state"]
#[derive(Debug)]
pub struct WriteRecovery {
    /// The operation containing the write's publication and recovery state.
    pub operation: AsyncWriteAllOperation,
    /// The failure that triggered recovery, or `None` when cancellation did.
    pub primary: Option<AsyncWriteAllOperationFailure>,
    /// An error returned while aborting a retained writer, if any.
    pub cleanup_error: Option<FsError>,
    /// The provider's confirmed result after cleanup, if cleanup succeeded.
    pub cleanup_outcome: Option<WriteAbortOutcome>,
}

/// Describes whether report writing failed before execution or needs recovery.
#[must_use = "handle the error or retain its recovery state"]
#[derive(Debug)]
pub enum WriteReportError {
    /// The operation could not be prepared before asynchronous execution.
    Preflight(AsyncWriteAllOperationFailure),
    /// The operation and any cleanup failure needed for reconciliation.
    Recovery(Box<WriteRecovery>),
}

/// Writes report bytes and retains ambiguous outcomes for caller
/// reconciliation.
///
/// Cancellation applies only to execution. Once execution completes or is
/// cancelled, any retained writer is aborted, and the operation state is
/// returned when the result cannot safely be treated as published.
pub async fn write_report(
    filesystem: &AsyncFileSystem,
    path: Path,
    bytes: Vec<u8>,
    cancel: impl Future<Output = ()>,
) -> Result<WriteOutcome, WriteReportError> {
    let mut operation = filesystem
        .begin_write_all(path, bytes, WriteOptions::default())
        .map_err(WriteReportError::Preflight)?;
    // Only the execute future enters the cancellation scope.
    let result = {
        let mut execution = pin!(operation.execute());
        let mut cancellation = pin!(cancel);
        poll_fn(|context| {
            if let Poll::Ready(result) = execution.as_mut().poll(context) {
                return Poll::Ready(Some(result));
            }
            if cancellation.as_mut().poll(context).is_ready() {
                return Poll::Ready(None);
            }
            Poll::Pending
        })
        .await
    };
    let primary = match result {
        Some(Ok(outcome)) => return Ok(outcome),
        Some(Err(failure)) => Some(failure),
        None => None, // The operation now records cancellation facts.
    };
    let cleanup = match operation.recovery() {
        Some(AsyncWriterRecovery::Opened(writer)) => Some(writer.abort_async().await),
        Some(AsyncWriterRecovery::Rejected(writer)) => Some(writer.abort_async().await),
        None => None,
    };
    let (cleanup_outcome, cleanup_error) = match cleanup {
        Some(Ok(outcome)) => (Some(outcome), None),
        Some(Err(error)) => (None, Some(error)),
        None => (None, None),
    };
    // Published means do not resend. Indeterminate requires reconciliation,
    // including when no writer was returned. A missing stat result is not
    // proof that a remote request cannot finish later.
    Err(WriteReportError::Recovery(Box::new(WriteRecovery {
        operation,
        primary,
        cleanup_error,
        cleanup_outcome,
    })))
}

/// Collects all report keys in a flat namespace, rejecting listings above
/// 1000 entries.
///
/// Returns the complete collection only after reaching the end of the stream.
/// A 1001st matching entry returns ResourceLimitExceeded; this helper returns
/// no partial collection on error. The limit does not bound provider-side
/// scanning or prefetch work. Applications that need partial progress should
/// consume the directory stream directly and retain that progress themselves.
pub async fn list_reports(filesystem: &AsyncFileSystem) -> Result<Vec<Path>, FsError> {
    let scope = ListScope::Namespace;
    let options = ListOptions::object_keys()
        .with_filter(Some(ListFilter::LiteralPrefix("reports/".to_owned())))
        .with_max_entries(Some(1000));
    let mut stream = filesystem.list(&scope, options).await?;
    let mut paths = Vec::new();
    while let Some(entry) = stream.next_entry_async().await? {
        paths.push(entry.path);
    }
    Ok(paths)
}
```

流中匹配条目不超过 1000 个且正常到达 EOF 时，函数才返回完整集合。出现第 1001 个条目时，
函数会返回 `ResourceLimitExceeded`，不会把此前收集到的 `Vec` 一并返回；因此不能把这次
失败的列举当成完整目录快照。条目上限不限制 provider 在后台扫描或预取的工作量。若应用需要
保留部分进度，应直接消费目录流并自行保存；若主动提前停止以截断结果，还必须明确标记结果不完整。

显式错误保存在 `primary` 中；取消时 `primary == None`，状态保存在 `operation`。
abort 失败后，返回对象同时保留 `cleanup_error` 和 writer。成功时，清理结果保存在
`cleanup_outcome`；它晚于且独立于 operation 快照。对于 rejected writer，该结果说明隔离会话的
清理情况，不保证未经验证的 provider 身份。没有 writer 时，仍可通过
`operation.filesystem()` 和 `operation.path()` 核查目标。没有句柄，或一次 `stat` 返回
`NotFound`，都不能证明远端请求稍后绝不会完成；核查方式取决于提供者的请求标识与完成保证。

| 执行事件 | 保留的信息 |
| --- | --- |
| 丢弃未轮询的执行 future | 保持 `Ready`，未调用提供者，数据仍由 operation 持有。 |
| 执行开始后取消 | `Failed(Indeterminate)`，保留已确认字节数和已取得的 writer。 |
| 成功 | `Completed`，字节数准确，释放已提交 writer 和原始数据。 |
| 显式失败 | 保留类型化发布状态、确认字节数和必要的恢复 writer。 |
| 再次执行 | `InvalidState`，不再调用提供者，历史状态和计数不变。 |
| 取走恢复 writer | 转移处理责任；后续恢复不改写 operation 的历史快照。 |

`begin_copy` 对异步流式复制采用相同的所有权原则。取消时持续持有 operation。
`Drop` 不创建执行器，也不承担必须确认完成的异步清理；需要确认时显式 await。

## 错误与诊断

`NonSensitiveMetadata` 在加入 metadata 时按标准敏感性策略检查键名，但值会原样保存。自动
`Debug` 输出只包含键名。通过 `get`、`iter` 或 `as_metadata` 显式读取值，不代表该值可以安全记录
或暴露。Provider 在保存诊断值前负责清洗原生错误、URI 和 SDK 输出；应用显式导出值前仍须遵循
自身的日志策略。

### 保证与错误决策

打开 writer 失败时，只有提供者明确报告 `FsEffectState::Unchanged` 且没有不确定错误，
才能证明没有副作用。缺少 effect、`Applied`、`PartiallyApplied` 或不确定证据，都让整次
write/copy 归为 `Indeterminate`。打开步骤已生效不代表整文件已发布。
`AlreadyExists + Skip` 也必须有明确的无副作用证据。调用提供者前的本地校验失败可确定未发布。

提交失败继续保留提交阶段的发布事实。`Published` 不能作为重发依据，但仍可能需要清理。
不要只凭错误名称判断能否重试。`exists` 仅对 `NotFound` 返回 false；权限、认证、超时和 I/O
错误都会继续返回错误。

同步 `FileReader` 读取中，普通中断以及未提供 effect 证据或明确为
`FsEffectState::Unchanged` 的类型化 `FsErrorKind::Interrupted`，可由聚合读取重试。
若类型化中断报告 `Applied`、`PartiallyApplied` 或 `Indeterminate`，reader 会将外层
错误类别设为 `io::ErrorKind::Other`。它的直接 payload 是原始失败调用的 `TransferError`；该
transfer error 的 raw I/O error 中再包含原始 `FsError`，保留 source、操作、路径和 provider
上下文。按以下顺序检查各层，再读取 effect：

```rust
let outer_io = error.raw_io_error().expect("外层 I/O 错误");
assert_eq!(io::ErrorKind::Other, outer_io.kind());
let failed_call = outer_io
    .get_ref()
    .and_then(|source| source.downcast_ref::<TransferError>())
    .expect("原始失败调用的 transfer error");
let typed = failed_call
    .raw_io_error()
    .and_then(io::Error::get_ref)
    .and_then(|source| source.downcast_ref::<FsError>())
    .expect("原始类型化文件系统错误");
assert_eq!(FsErrorKind::Interrupted, typed.kind());
let effect = typed.effect_state();
```

失败调用的 `TransferError` 保留 provider 调用进度和 `FsError` 的 source/上下文。聚合错误的
进度还可能包含失败调用之前已成功读取的前缀。不能只因类型化错误的 kind 是 `Interrupted` 就重试。
聚合读取失败前可能已向目标缓冲区写入部分数据；reader 不会回滚这些字节。

直接使用 `FileWriter` 或 `AsyncFileWriter` 时，可分别查看 `state()`、
`has_confirmed_publication()` 和 `cleanup_state()`。发布访问器记录本会话曾有过的明确发布证据；
`false` 不证明没有副作用。确认发布后不要重新提交写入；需要核查时检查清理状态，并同时保留
原始提交错误和清理错误。后续 abort 结果不会抹去发布历史。

请求区分尽力而为和必须满足的保证。`WriteOutcome`、`RenameOutcome` 和 `CopyOutcome`
报告 durability 信息；`PersistOutcome` 报告发布和清理，但没有 durability 字段，临时资源
持久化成功本身不能证明已完成持久同步。原子性与持久性不同，二者不能互相
推导。静态不可能满足的 required 保证会在 I/O 前拒绝，完成后还会核验实际 outcome；已知发布
之后发现保证不满足，不能把结果改写为未产生变化。

`PersistOptions::default()` 默认不覆盖目标、要求 `AtomicityRequirement::Required`、保留
portable metadata，且不创建父目录。Required 原子性不等于持久性保证。业务可以接受较弱原子性
时，才显式设置 `with_atomicity(AtomicityRequirement::Preferred)`；这也不保证持久化一定成功。
选项和默认值见 [`PersistOptions` Rustdoc](https://docs.rs/qubit-fs/0.6/qubit_fs/temp/struct.PersistOptions.html)。

没有原生 copy，或提供者明确无副作用地拒绝 fast path 后，门面可以执行允许范围内的文件
流式复制；原生复制失败不会触发自动重试。`CopyMethod::Streamed` 仅表示门面拥有的流式回退；
provider 自行完成客户端流式传输时报告 `CopyMethod::Native`。要求原子性并不一律排除流式回退。
复制文件或对象时，
若使用 `Fail` 冲突策略，且 `CopyOptions::validate_against` 接受所需的 `AtomicFileCopy` 能力、
目标 writer 支持 `AtomicReplace`，则原生路径无副作用地拒绝后仍可回退。仅有 `AtomicReplace`
不足以通过复制预检。门面向 `CreateNew` writer 传递 Required 原子性，并在提交后核验实际结果。
`Skip` 与 Required 的组合、`Overwrite` 仍不能回退；要求服务端或持久复制、目录树模式、元数据保留、
创建父目录、continue-on-error、改变符号链接策略也保持原有限制。实际源必须是文件或对象。
Required 原子性不等于持久性。writer 若以非原子方式发布，门面会返回 provider 契约违例并保留
`Published` 事实；不得重试或回滚这次复制。必需的服务端复制若不受支持，会在分派前拒绝；
Conditional 支持允许 provider 尝试该请求，但成功 outcome 仍须报告 `CopyMethod::ServerSide`，
且不允许流式回退。`CopyOptions::max_entries` 会作为源条目处理预算交给 provider。门面只将
已完成资源数与 skipped 数校验为可验证下界，并单独检查 `failed`；`CopyStats` 无法证明 provider
实际扫描或处理的总条目数，因此该校验不等于完整扫描配额。`CopyOptions::deadline` 是从 operation 构造时开始
累计的协作式预算，在阶段边界检查，不是能打断任意 Pending future 的定时器。提供者错误仍是主错误。
`failed` 表示该统计快照所记录的失败；即使 continue-on-error 已关闭，失败部分统计中的该值也可能非零。
流式回退在目标 writer 打开后失败时会记录一个失败条目；writer 打开前失败则可能没有部分统计。
应使用 `CopyFailure::state()` 或 `AsyncCopyFailure::state()` 判断发布确定性；不能从 `failed` 或统计快照
推导目标是否已发布，也不能据此判断是否启用了继续执行。
流式回退打开目标 writer 后，`WriterState::Open` 不能证明目标处于隔离状态或未发生变化。在 provider
在确认 commit 或 abort 结果前发生读取、写入或 deadline 错误时，失败状态为 `Indeterminate`；commit
失败则采用 provider 提供的类型化发布状态。不能仅凭尚未 commit 或没有确认写入字节推断 `Unchanged`，
该状态需要明确的未发布证据。保留恢复 writer 以执行显式 abort 或核查。后续恢复结果不会改写原始复制失败
的状态和统计快照，须单独处理。不能仅因尚未执行 commit 就自动重试。

临时文件和目录有独立的所有权生命周期，提供 `cleanup`、`keep` 和 `persist`。0.3 的
恢复快照包含两个相互独立的维度：保留的目标发布事实，以及当前源资格。

| `PersistFailureState` | 保留的目标事实 | 源资格 | 安全的下一步 |
| --- | --- | --- | --- |
| `NotPublished` | 未发布 | 仍拥有 | 修正目标后重试，或清理 |
| `NotPublishedSourceIndeterminate` | 未发布 | 不确定 | 只读核查；不得删除可能的替换物 |
| `NotPublishedSourceCleanupRequired` | 未发布 | 需要清理 | 只重试 cleanup |
| `NotPublishedSourceReleased` | 未发布 | 已释放 | 不再执行源操作 |
| `PublishedSourceRetained` | 已发布 | 需要清理 | 保留目标，只清理残留源 |
| `PublishedSourceIndeterminate` | 已发布 | 不确定 | 保留目标事实，只读核查源 |
| `PublishedSourceReleased` | 已发布 | 已释放 | 不得再次发布 |
| `Indeterminate` | 不确定 | 不确定 | 核查后处理，不自动重试 |

`PersistFailure::publication_target()` 表示最近一次明确确认的目标，而不只是失败调用传入的
目标。资源先前已经发布后，非法重试会在 provider I/O 前被拒绝；门面错误仍可能保留先前的
`PublishedSource*` 状态和目标，但这份快照不表示重试又发布了一次。cleanup 错误和异步
取消同样保留目标历史。源资格一旦不确定，后续路径或选项错误不能把它恢复为可拥有状态。
选择重试、cleanup 或只读核查前，应同时查看 `failure.state()`、
`failure.publication_target()` 和句柄的 `TempResourceState`。

### 打开失败与恢复协议

同步、异步门面的 `open_writer`、`create_temp_file` 和 `create_temp_directory`
均返回 `OpenFailure<R>`。恢复时应区分四种情形：

1. `Preflight` 表示本地校验在 provider I/O 前拒绝请求，没有 provider session。
2. `ProviderOpen` 表示打开失败，且没有返回有效 envelope。writer 打开失败时没有门面恢复
   session。临时资源打开可通过 provider 的 recoverable SPI 返回部分创建资源的清理 session；
   兼容旧 create 方法的默认桥接只包装错误，不会提供 session。
3. `OutcomeValidation` 表示 provider 已返回 session，但其身份、资源 kind 或请求位置未通过门面校验。
   错误会持有 `RejectedWriter`、`RejectedAsyncWriter`、`RejectedTempResource` 或
   `RejectedAsyncTempResource`，仅有显式 abort/cleanup 权限。
4. 已保留恢复 session 后，清理失败或已轮询的异步清理 future 被取消，会保留 session 并记录
   `RecoveryCleanupState::Indeterminate`；丢弃未轮询的 future 不改变状态。确认清理后记录
   `Completed`，再次清理返回 `InvalidState`，不再调用 provider。

应用应保留 `OpenFailure`，或用 `take_recovery` 接管 session；库不提供会丢失恢复责任的普通
`FsError` 转换。Rejected handle 不提供写入、commit、keep、persist 或原始 session；Drop 不启动
清理，也不调用 `cancel_on_drop`。清理必须依据 session 实际拥有的资源，不能依据未校验的诊断路径。
公开清理错误只使用已配置的 provider 和已知请求路径；没有 parent 的临时请求不伪造路径。主失败和清理错误
应同时保留。除非 provider 通过 recoverable temporary-create SPI 交回清理权限，否则打开失败或取消前在
provider 内部创建的资源仍由 provider 负责保留和回收。

临时请求指定 `parent` 时，门面会核对返回路径与请求位置：层级路径必须是组件级严格后代；provider
可将相对 parent 投影为保留同一组件前缀的绝对逻辑路径，绝对 parent 则要求返回绝对路径。
ObjectKey 路径必须保留原始前缀（返回键可以等于此前缀）。ProviderSpecific 路径及未指定
parent 的请求由 provider 决定位置。该词法校验不构成宿主文件权限或符号链接隔离保证。

整文件写入和复制通过 `WriterRecovery` / `AsyncWriterRecovery` 交回资源：
`Opened` 是已验证 writer，`Rejected` 只有清理权限。用 `recovery`、适用时的
`recovery_mut` 及 `take_recovery` 替代旧的 writer 专用访问器。
同步 `WriteAllFailure::state()` 和 `written_bytes()` 保存失败时的事实，包括短写确认
字节数和确切提交状态；abort 或取走会话都不改写历史。`into_parts` 返回错误、状态、
已确认字节数和恢复会话。对于打开阶段的 copy 碰撞，只有 provider 打开失败、明确证明无副作用且没有隔离会话
时，才能把碰撞按 Skip 处理；打开身份违例仍是结果不确定的失败。
异步 writer 只有在 `RetryableNotPublished` 时才保持打开并允许显式再次提交；
`NotPublished` 已是终态，只能执行合法 abort。`Published` 不应重发，`Indeterminate` 需要核查。
## 排障

- 找不到文件系统：配置后端或通过 registry 取得门面，核心库不会自行选择提供者。
- 保证不受支持：核对有效能力和请求选项，再由应用决定更换提供者或调整要求。
- 列举中途失败：保存已处理进度，并考虑后端一致性，不要假定快照语义。
- 写入或复制结果不确定：持续持有 operation 和错误，先判断发布事实，再核查，避免隐式重试。
- URI 被拒绝：凭据留在配置边界；`expose_unredacted` 仅用于受控消费，不能用于日志或缓存键。
- 存在私有敏感字段：传入显式脱敏策略，标准策略仍是不可移除的底线；提供者应在构造规范 `Uri` 前移除未识别的私有凭据。
- 内存和资源：`Vec` 所有权使整文件内存成本可见。为读取、列举、复制和临时资源设置适当限制；声明的限制不是并发请求的总配额。

## 限制与最佳实践

可移植契约不会把对象键变成层级路径，不保证所有后端支持全部能力，也不实现跨文件系统 move。
平台行为和根目录权限边界由具体后端提供。

### 读取窗口与分配上限

`ReadOptions::validate()` 在能力检查、前缀优化和 provider I/O 之前拒绝显式
 offset + length 溢出，错误为 `InvalidOptions`；未提供 offset 时按零计算。
零长度请求仍检查或打开资源，不能吞掉不存在、权限等错误。到达或超过 EOF 的窗口为空，
跨越 EOF 时返回可读取的后缀。metadata 描述完整资源，不表示窗口大小，也不承诺快照。

同步、异步 `read_all` 和 `read_prefix` 共用可失败的几何扩容缓冲。metadata 只是提示，
即使长度极大也不会据此预分配整份对象，或在读取前拒绝实际很短的流。分配失败返回
`ResourceLimitExceeded`，并保留
底层分配错误 source。`read_all` 可以多读一个字节确认超限；`read_prefix` 不读取前缀
上限以外的探测字节。这些上限约束返回长度和消费量，不等于进程 RSS 或 provider／网络
预取上限。本地 provider 的范围能力为 Conditional，自动缩小前缀请求仍只对声明
Guaranteed `RangeRead` 的 provider 生效。

### 从同一已打开对象的多个位置采样

当一次任务要读取互不相邻的数据（例如文件头和尾部）时，可使用可选的随机读取会话。
只打开一次，再把调用方缓冲区和偏移传给 `read_at`；每次读取都显式指定位置，不共享公开游标：

```rust
let mut reader = filesystem
    .open_random_access_reader(&path, ReadOptions::default())?;
let opened_len = reader.len();
let mut header = [0; 8];
let header_count = reader.read_at(0, &mut header)?;
// 短读是允许的；header[..header_count] 是本次调用读出的有效数据。
let mut tail = [0; 8];
let tail_offset = opened_len.saturating_sub(tail.len() as u64);
let tail_count = reader.read_at(tail_offset, &mut tail)?;
// 使用 tail[..tail_count]，并在所有采样结束前保留 reader。
```

缓存的 `len()` 来自打开对象的 metadata，限定本会话可读取的范围。它不是内容快照：原地修改
可能被读到，文件缩短可能导致短读或 EOF；打开后增长的部分不属于本会话范围。空输出缓冲区返回 0
但不表示观察到 EOF。请求范围不溢出且偏移达到或超过打开时长度时，也会在不调用 provider 的情况下
返回 0。对于该上界内的非空请求，provider 返回 0 才表示该请求观察到 EOF。遇到短读时，应推进偏移并切片
剩余缓冲区。读取报错后应丢弃缓冲区，因为 provider
可能已在返回错误前写入部分数据。

该 operation 是可选的。打开时若返回 `UnsupportedOperation` 或 `UnsupportedCapability`，
应用可以改用已有的按路径读取流程。其他打开错误不能触发这种回退；会话读取报错或取消后，
也不能按路径重新打开，否则不同对象的数据可能混在同一结果中。SPI 默认行为见 provider 指南。
异步读取的 future 会独占借用目标缓冲区，直到完成或被丢弃。取消会结束这次借用，但不代表
远端操作已停止；丢弃可能含有部分数据的缓冲区，再用同一个 reader 从新偏移读取。Provider
不得在 future 结束后继续持有或修改该缓冲区。

### 使用有界读取采样较大范围

`read_at` 会对每次调用执行 provider 的 `max_read_range_bytes` 限制，不会自动拆分较大的请求。
下面仅用于文档夹具的 helper 通过调用方持有的 reader 读取较大的样本。有限 Maximum 限制每个分段，
不限制样本总长度。`Unknown` 表示未报告稳定上限，并不保证后端接受任意大的请求。成功读取到
0 字节表示到达 EOF，函数返回已填充数量，因此结果可以短于输出缓冲区。

先打开一次 reader，再将它与打开它的 filesystem 一起传入 helper。filesystem 提供已配置的限制和
provider 上下文，因此 reader 与 filesystem 必须配对。例如：

```rust
let mut reader = filesystem.open_random_access_reader(&path, ReadOptions::default())?;
let count = sample(&filesystem, &mut reader, offset, &mut output)?;
```

发生错误时，之前的调用或失败调用可能已写入输出缓冲区，应丢弃整个样本。helper 不会自动重试、
切换路径或重新打开资源。异步 future 完成或被丢弃前会借用 reader 和输出缓冲区。若正在执行的
future 被取消，应先让它 drop、丢弃其中的部分输出，再用同一个 reader 和新的缓冲区开始下一次采样。
不要把失败或取消的样本拼入新结果。保留同一 session 不代表内容快照：原地修改可能被读到，文件缩短
可能导致短读或 EOF，打开后增长的部分则不在可读范围内。

同步示例与异步示例使用相同的 `FileSystem`、reader 会话、偏移和输出参数：

<!-- example: random-access-sampling -->
```rust
//! Samples caller-owned storage from one opened random-access session.
//!
//! A finite provider range limit bounds each read request, not the sample's
//! total size. Errors can follow partial writes, so callers must discard the
//! output on error. This helper never retries or reopens the path.
use qubit_fs::FileSystem;
use qubit_fs::FsError;
use qubit_fs::FsResult;
use qubit_fs::error::FsErrorKind;
use qubit_fs::error::FsOperation;
use qubit_fs::metadata::FileSystemLimit;
use qubit_fs::read::RandomAccessReader;

/// Reads a sample in provider-sized ranges, retaining one opened session.
///
/// `reader` must have been opened by `filesystem`, which supplies this sample's
/// configured limits and provider context.
///
/// A short positive read advances to the next offset. A zero read ends the
/// sample and returns the number of bytes filled; it does not claim the output
/// was filled. `Unknown` does not guarantee that a backend accepts an
/// arbitrarily large request. On any error, discard `output` because it may
/// contain bytes from earlier or partially completed reads.
///
/// # Parameters
///
/// - `filesystem`: The filesystem that opened `reader` and supplies its range
///   limit and provider context.
/// - `reader`: The already-open random-access reader to sample from.
/// - `offset`: The starting byte offset in the opened resource.
/// - `output`: Caller-owned storage that receives sampled bytes.
///
/// # Returns
///
/// The number of bytes filled, which may be less than `output.len()` when the
/// reader reaches the end of the resource.
///
/// # Errors
///
/// Returns a contextual error when the range is invalid or a read fails. The
/// output may contain bytes from earlier reads or a partial read and must be
/// discarded on error.
pub fn sample(
    filesystem: &FileSystem,
    reader: &mut RandomAccessReader,
    offset: u64,
    output: &mut [u8],
) -> FsResult<usize> {
    let path = reader.info().path().clone();
    let limit = filesystem.properties().limits().max_read_range_bytes();
    let mut position = offset;
    let mut filled = 0;
    if output.is_empty() || position >= reader.len() {
        return Ok(0);
    }
    let output_len = u64::try_from(output.len()).map_err(|_| {
        FsError::new(
            FsErrorKind::InvalidOptions,
            FsOperation::Read,
            "sample length cannot be represented",
        )
        .with_path(path.clone())
        .with_provider(filesystem.properties().info().provider_id())
    })?;
    position.checked_add(output_len).ok_or_else(|| {
        FsError::new(FsErrorKind::InvalidOptions, FsOperation::Read, "sample range overflows")
            .with_path(path.clone())
            .with_provider(filesystem.properties().info().provider_id())
    })?;
    let segment_limit = match limit {
        FileSystemLimit::Maximum(maximum) => usize::try_from(maximum).unwrap_or(usize::MAX),
        FileSystemLimit::Unknown | FileSystemLimit::Unbounded | FileSystemLimit::NotApplicable => usize::MAX,
    };
    if segment_limit == 0 {
        return Err(FsError::new(
            FsErrorKind::ResourceLimitExceeded,
            FsOperation::Read,
            "random-access sample cannot progress with a zero range limit",
        )
        .with_path(path.clone())
        .with_provider(filesystem.properties().info().provider_id()));
    }
    while filled < output.len() && position < reader.len() {
        let request_len = (output.len() - filled).min(segment_limit);
        let count = reader.read_at(position, &mut output[filled..filled + request_len])?;
        if count == 0 {
            break;
        }
        let count_u64 = u64::try_from(count).map_err(|_| {
            FsError::new(
                FsErrorKind::InvalidOptions,
                FsOperation::Read,
                "read count cannot be represented",
            )
            .with_path(path.clone())
            .with_provider(filesystem.properties().info().provider_id())
        })?;
        position = position.checked_add(count_u64).ok_or_else(|| {
            FsError::new(
                FsErrorKind::InvalidOptions,
                FsOperation::Read,
                "sample offset overflows",
            )
            .with_path(path.clone())
            .with_provider(filesystem.properties().info().provider_id())
        })?;
        filled += count;
    }
    Ok(filled)
}
```

<!-- example: random-access-sampling-async -->
```rust
//! Samples caller-owned storage asynchronously from one opened session.
//!
//! A finite provider range limit bounds each read request, not the sample's
//! total size. Errors or cancellation can follow partial writes, so discard
//! the output and do not reopen the path.
use qubit_fs::AsyncFileSystem;
use qubit_fs::FsError;
use qubit_fs::FsResult;
use qubit_fs::error::FsErrorKind;
use qubit_fs::error::FsOperation;
use qubit_fs::metadata::FileSystemLimit;
use qubit_fs::read::AsyncRandomAccessReader;

/// Reads a sample in provider-sized ranges, retaining one opened session.
///
/// `reader` must have been opened by `filesystem`, which supplies this sample's
/// configured limits and provider context.
///
/// A short positive read advances to the next offset. A zero read ends the
/// sample and returns the number of bytes filled. `Unknown` does not guarantee
/// that a backend accepts an arbitrarily large request. If this future is
/// cancelled or returns an error, discard `output`; the buffer may contain
/// partial data and this helper does not retry or reopen the path.
///
/// # Parameters
///
/// - `filesystem`: The filesystem that opened `reader` and supplies its range
///   limit and provider context.
/// - `reader`: The already-open asynchronous random-access reader to sample
///   from.
/// - `offset`: The starting byte offset in the opened resource.
/// - `output`: Caller-owned storage that receives sampled bytes.
///
/// # Returns
///
/// The number of bytes filled, which may be less than `output.len()` when the
/// reader reaches the end of the resource.
///
/// # Errors
///
/// Returns a contextual error when the range is invalid or a read fails. The
/// output may contain bytes from earlier reads or a partial read and must be
/// discarded on error.
pub async fn sample_async(
    filesystem: &AsyncFileSystem,
    reader: &mut AsyncRandomAccessReader,
    offset: u64,
    output: &mut [u8],
) -> FsResult<usize> {
    let path = reader.info().path().clone();
    let limit = filesystem.properties().limits().max_read_range_bytes();
    let mut position = offset;
    let mut filled = 0;
    if output.is_empty() || position >= reader.len() {
        return Ok(0);
    }
    let output_len = u64::try_from(output.len()).map_err(|_| {
        FsError::new(
            FsErrorKind::InvalidOptions,
            FsOperation::Read,
            "sample length cannot be represented",
        )
        .with_path(path.clone())
        .with_provider(filesystem.properties().info().provider_id())
    })?;
    position.checked_add(output_len).ok_or_else(|| {
        FsError::new(FsErrorKind::InvalidOptions, FsOperation::Read, "sample range overflows")
            .with_path(path.clone())
            .with_provider(filesystem.properties().info().provider_id())
    })?;
    let segment_limit = match limit {
        FileSystemLimit::Maximum(maximum) => usize::try_from(maximum).unwrap_or(usize::MAX),
        FileSystemLimit::Unknown | FileSystemLimit::Unbounded | FileSystemLimit::NotApplicable => usize::MAX,
    };
    if segment_limit == 0 {
        return Err(FsError::new(
            FsErrorKind::ResourceLimitExceeded,
            FsOperation::Read,
            "random-access sample cannot progress with a zero range limit",
        )
        .with_path(path.clone())
        .with_provider(filesystem.properties().info().provider_id()));
    }
    while filled < output.len() && position < reader.len() {
        let request_len = (output.len() - filled).min(segment_limit);
        let count = reader
            .read_at(position, &mut output[filled..filled + request_len])
            .await?;
        if count == 0 {
            break;
        }
        let count_u64 = u64::try_from(count).map_err(|_| {
            FsError::new(
                FsErrorKind::InvalidOptions,
                FsOperation::Read,
                "read count cannot be represented",
            )
            .with_path(path.clone())
            .with_provider(filesystem.properties().info().provider_id())
        })?;
        position = position.checked_add(count_u64).ok_or_else(|| {
            FsError::new(
                FsErrorKind::InvalidOptions,
                FsOperation::Read,
                "sample offset overflows",
            )
            .with_path(path.clone())
            .with_provider(filesystem.properties().info().provider_id())
        })?;
        filled += count;
    }
    Ok(filled)
}
```

### 列表 metadata 与流结束

`ListOptions::with_include_metadata(true)` 要求每个返回条目都带 metadata。若某条目缺少
metadata，流会失败，不会返回缺少 metadata 的条目。同步 `DirectoryStream` 首次
`next_entry()` 返回 `None` 表示已观察到 EOF 并结束；之后再次调用会返回 `InvalidState`。
流发生失败后，必须重新打开才能再次枚举。

### 临时资源发布后的清理

即使成功的 `PersistOutcome` 将清理状态报告为 `ResidualTemporaryContainer`，发布仍然成功。
`Complete` 表示私有临时容器已移除；`ResidualTemporaryContainer` 表示发布成功但私有数据仍存在。
它不代表发布失败，也不表示已发布源仍由句柄控制。outcome 保留键名通过敏感性检查的
`diagnostics()`，值原样保存；provider 在保存诊断前负责清洗值。portable API 不提供私有容器定位或清理重试能力，provider 也不承诺
后台清理。不要重复发布或清理已发布目标。句柄进入 `Persisted` 或 `Kept` 状态后即为终态，之后调用
`cleanup`、`persist` 或 `keep` 都会被拒绝。

同步 `TempFile` 或 `TempDirectory` 句柄处于 `Owned` 或 `CleanupRequired` 状态时被丢弃，
会在当前线程同步调用 provider cleanup；该调用可能执行 I/O 或阻塞，Drop 会忽略清理错误。
需要判断结果时应显式调用 `cleanup()`。若显式调用失败且状态仍为 `CleanupRequired`，之后的 Drop
可能再次尽力清理，因此不能假定 cleanup 总共只调用一次。处于 `Cleaned`、`Persisted`、`Kept` 或
`Indeterminate` 状态时，门面不会在 Drop 中调用 session cleanup。异步句柄和 rejected 句柄遵循各自的
取消及显式恢复契约；不能推断所有临时句柄都会自动删除资源。详见[架构中的临时资源](file_system_design.zh_CN.md#临时资源)。

丢弃未轮询的 cleanup future 不改变状态。cleanup 返回 Pending 后被取消，只使源变更权限不确定，
保留目标此前已确认发布或未发布的事实。后续 persist 或 keep 仍被拒绝，其失败快照保留这一区分；
该信息不构成再次变更源资源的权限。

## 托管操作与 0.3 迁移

^0.6 保留 `FileSystem` 与 `AsyncFileSystem` 的现有直接方法，但明确标为**非托管**操作：它们不通过
`qubit-operation` 获得取消、释放或 settlement 跟踪。binding 提交的目标由传入的 manager view 决定：
根 manager view 提交到 manager 根级；`scope.manager()` 则保留该 view 表示的 parent 目标。
`FsExecutionBinding::with_group` 在当前目标上叠加 group 归属，包括 parent 目标。另一种入口是 facade 的
`submit_*_in`：它接收活动 parent scope 参数，并将操作作为子项提交到该 scope 下。下面的同步与异步示例使用
根 manager view；需要 parent 归属时，可绑定 parent manager view，或向 facade 传入 scope。文件系统库不会创建
替代用的根 manager，也不会保留借用的 scope。

旧的直接 facade 方法使用 facade 自身的 SPI 和缓存属性，预检由 facade 负责；它们仍是非托管入口。
托管 facade 的 `submit_*_in` 则接收显式 provider，由 provider 负责托管准备和 provider 专属预检，
parent manager 负责准入并确定子操作归属。准备或准入拒绝时会返还未认领的请求；这些入口不会用
facade 自身的 SPI 或缓存属性替代显式 provider。

<a id="managed-read-example"></a>

<!-- example: managed-read -->
```rust
use qubit_fs::FsExecutionBinding;
use qubit_fs::FsOwnedReadRequest;
use qubit_fs::Path;
use qubit_fs::ReadAllOptions;
use qubit_fs_documentation_examples::managed_read_support::MemoryReadProvider;
use qubit_operation::ManagerOptions;
use qubit_operation::OperationManager;
use qubit_operation::OperationOutcome;
use qubit_operation::ShutdownMode;

pub fn read_report() -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let manager = OperationManager::new(ManagerOptions::default())?;
    let provider = MemoryReadProvider::new();
    let binding = FsExecutionBinding::new(manager.clone());
    let request = FsOwnedReadRequest {
        path: Path::parse("/report.txt")?,
        options: ReadAllOptions::default(),
    };
    let mut operation = binding
        .submit_read_all(&provider, request)
        .map_err(|failure| std::io::Error::other(format!("managed read rejected: {failure:?}")))?;
    let outcome = operation.wait_outcome()?;
    let bytes = match outcome {
        OperationOutcome::Succeeded(bytes) => bytes,
        other => return Err(format!("unexpected managed read outcome: {other:?}").into()),
    };
    assert_eq!(bytes, b"report ready");
    operation.wait_settlement()?;
    let _shutdown = manager.request_shutdown(ShutdownMode::Drain).wait()?;
    Ok(bytes)
}

pub fn rejected_request() -> (FsOwnedReadRequest, bool) {
    let manager = OperationManager::new(ManagerOptions::default()).expect("manager creation succeeds");
    let provider = MemoryReadProvider::rejecting();
    let binding = FsExecutionBinding::new(manager.clone());
    let request = FsOwnedReadRequest {
        path: Path::parse("/report.txt").expect("valid path"),
        options: ReadAllOptions::default(),
    };
    let failure = match binding.submit_read_all(&provider, request) {
        Ok(_) => panic!("provider preparation must reject"),
        Err(failure) => failure,
    };
    let (admission, preparation, request) = failure.into_parts();
    assert!(admission.is_none());
    assert!(preparation.is_some());
    let _shutdown = manager
        .request_shutdown(ShutdownMode::Drain)
        .wait()
        .expect("manager shuts down");
    (request, provider.io_started())
}
```

异步形式同样通过根 manager view 提交；group binding 会在当前目标上叠加组归属，parent view 保留 parent 归属。异步形式使用应用的 manager 和异步 shutdown observer，等待 typed outcome 与 settlement；它不会选择运行时。fixture 辅助函数 [`shutdown_manager_async`](https://github.com/qubit-ltd/rs-fs/blob/dev-starfish/tests/fixtures/documentation_examples/src/managed_read_support.rs) 展示了完整的异步关闭等待路径。

最后一个 publisher 在发布事实前释放 effect reservation 时，快照会变为
`FsEffectSnapshot::Closed`，最终效果等待会返回 `FsEffectObservationError::PublisherClosed`。
这表示无法再取得最终事实，provider effect 仍未知。子操作停止也不能证明已启动的 provider effect 已回滚。

<a id="managed-read-async-example"></a>

<!-- example: managed-read-async -->
```rust
use qubit_fs::FsExecutionBinding;
use qubit_fs::FsOwnedReadRequest;
use qubit_fs::Path;
use qubit_fs::ReadAllOptions;
use qubit_fs_documentation_examples::managed_read_support::MemoryReadProvider;
use qubit_fs_documentation_examples::managed_read_support::shutdown_manager_async;
use qubit_operation::ManagerOptions;
use qubit_operation::OperationManager;
use qubit_operation::OperationOutcome;

pub async fn read_report_async() -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let manager = OperationManager::new(ManagerOptions::default())?;
    let provider = MemoryReadProvider::new();
    let binding = FsExecutionBinding::new(manager.clone());
    let request = FsOwnedReadRequest {
        path: Path::parse("/report.txt")?,
        options: ReadAllOptions::default(),
    };
    let mut operation = binding
        .submit_read_all_async(&provider, request)
        .map_err(|failure| std::io::Error::other(format!("managed read rejected: {failure:?}")))?;
    let outcome = operation.wait_outcome().await?;
    let bytes = match outcome {
        OperationOutcome::Succeeded(bytes) => bytes,
        other => return Err(format!("unexpected managed read outcome: {other:?}").into()),
    };
    assert_eq!(bytes, b"report ready");
    let _settlement = operation.wait_settlement().await;
    shutdown_manager_async(&manager).await?;
    Ok(bytes)
}

pub async fn rejected_request_async() -> (FsOwnedReadRequest, bool) {
    let manager = OperationManager::new(ManagerOptions::default()).expect("manager creation succeeds");
    let provider = MemoryReadProvider::rejecting();
    let binding = FsExecutionBinding::new(manager.clone());
    let request = FsOwnedReadRequest {
        path: Path::parse("/report.txt").expect("valid path"),
        options: ReadAllOptions::default(),
    };
    let failure = match binding.submit_read_all_async(&provider, request) {
        Ok(_) => panic!("provider preparation must reject"),
        Err(failure) => failure,
    };
    let (_, _, request) = failure.into_parts();
    shutdown_manager_async(&manager).await.expect("manager shuts down");
    (request, provider.io_started())
}
```

写入、复制和重命名使用对应的 `submit_*` 方法，并传入 `FsEffectSlotPool`。
返回值包含 operation 和独立只读的效果观察端口。按需读取 typed outcome 与效果事实，归还所有资源引用，
然后等待 settlement。提前得到 `Stopped` 不代表 provider 效果已回滚；settlement 确认资源释放，
不会改变单独观察到的发布事实。不要在仍持有 settlement 必须释放的资源引用时等待 settlement。

迁移会有意改变 provider SPI。provider 增加 `ManagedFsReadSpi`、`ManagedFsMutationSpi` 和
`ManagedFsTreeSpi` 准备协议；准备拒绝时原样返还 owned request。准备阶段只预留容量，不执行 I/O；
manager 准入后才激活。未认领的请求可从提交失败中取回；认领后的失败通过 operation 的 typed outcome 表示。
provider 必须保留清理责任，直到清理或恢复得到确认。

`ProviderOperations` 记录已实现的入口。同步与异步 capability profile 分别把这些入口映射为
`Unsupported`、`Conditional` 或 `Guaranteed`。仅有入口最多表示 conditional support，不能推导快照读取、
原子发布、持久性或其他更强保证。无法满足的 Required 保证必须在副作用前拒绝。

`async` 默认关闭，仅提供异步 API，不启动线程，也不选择执行器。托管工作和清理仍在运行时，应用须保持 manager
有效。应用关闭时先完成或保留恢复任务，关闭文件系统自有的服务/组；确认其他客户端也不再需要共享 manager 后，
再由应用关闭 manager。本库不会替调用方关闭应用所有的 manager。

reservation 是唯一发布者；状态事实通过 `reservation.publish(FsEffectFact::State(state))` 发布，observer
没有 `publish` 或 `publish_fact` 操作。每个存活的 `wait_final_async()` future 按自身身份最多对应一个私有注册。
重复 poll 会替换该 future 的 waker；不同 future 即使共享同一个 waker，仍是独立注册。future 被 drop 或返回
`Ready` 时注销，替换 waker 会释放旧 waker。发布在锁内移除注册，并在解锁后唤醒。因此，存活注册数随当前等待
future 变化，而不随 poll 次数累积。

独立的 `tests/fixtures/core_consumer` Cargo 测试通过同级源码依赖验证同步公开 API。文档检查器只会将
指南片段与已入库示例源文件作文本比对。Rustdoc 构建与可执行示例集成分别提供独立证据；这些检查都不能
证明从 crates.io 安装的发布包兼容。

## 延伸阅读

- [README](../README.zh_CN.md)
- [English user guide](user_guide.md)
- [架构设计](file_system_design.zh_CN.md)
- [English architecture](file_system_design.md)
- [docs.rs API 文档](https://docs.rs/qubit-fs)
- [仓库地址](https://github.com/qubit-ltd/rs-fs)

<a id="托管操作与-03-迁移"></a>
