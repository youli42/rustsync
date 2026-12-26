# #36 第四轮回收优化复测

基线为 `251eebe`。保留删除前引用复核、锁冲突重试和安全策略。优化将候选引用检查合并为每批少量 SQL 查询，并复用目录项元数据。另试验了更小批次和 5 ms 重试等待，慢盘尾延迟恶化后已放弃，最终保留批次 6–24 和 1 ms 批间让出。

在同一 Windows x64、本机回环、1024 个过期缓存、4 × 600 KiB 同步、三轮条件下，最终候选的本机完整回收中位数约 0.37 秒，写锁 P95 约 0.28 秒。慢盘注入仍受调度影响，完整回收中位数约 2.2 秒，写锁尾部约 1.4 秒。与上一轮相比，SQL 查询和目录元数据优化减少了正常回收时间。慢盘尾延迟仍不稳定，未宣称完全通过。

专项新增引用、独占块库、共享删除失败、批间退出重启、缓存与预览引用保护均通过。当前文件、历史、快照和回收站逐字节恢复通过。三轮矩阵中曾出现一次 SQLite busy，脚本现在只对明确的 `database is locked` 自动重试一次，其他错误仍失败。

最后验证命令

```powershell
cargo fmt --all -- --check
cargo clippy -p rustsync --locked -j2 --all-targets -- -D warnings
cargo test --locked -j2 --lib -- catalog::reclaim chunking::tests repair_pre_split --test-threads=1
cargo test --locked -j2 --test storage_layout --test repair_blocks --test retention --test delete_selection --test snapshots --test history_review -- --test-threads=1
python scripts/perf_matrix.py --compare gc
```

慢盘为删除调用前的 1 ms 延迟注入，不能代替真实慢盘、网络或断电测试。
