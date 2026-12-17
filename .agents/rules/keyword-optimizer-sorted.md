---
description: apply_keyword_optimizers_batch / apply_keyword_optimizers 的 sorted 参数必须由调用方按 priority 升序排列，禁止在函数内部排序
condition: "apply_keyword_optimizers"
scope: "tool:edit(crates/hare-core/src/plugin_framework/candidate_pipeline.rs), tool:write(crates/hare-core/src/plugin_framework/candidate_pipeline.rs)"
---

# apply_keyword_optimizers 调用规范

`apply_keyword_optimizers_batch(names, sorted)` 及单条包装 `apply_keyword_optimizers(name, sorted)` 的参数 `sorted` **必须** 由调用方按 `get_priority()` 升序排列后传入。函数内部**不执行**排序。

## 原因

- `collect()` 在外部只排序一次 `sorted`，随后一次性传入 `self.process_candidates_batch(raw, &sorted, &injectors).await`，内部批量调用 `Self::apply_keyword_optimizers_batch(&names, sorted).await`
- `generate_keywords_for_name()`（调试路径）自行排序一次后调用单条包装 `Self::apply_keyword_optimizers(name, &sorted).await`（内部委托 `apply_keyword_optimizers_batch(&[name], sorted)`）
- 在函数内部重复排序会破坏调用方一次性排序复用的契约，并模糊 DAG 依赖执行序（producer `priority` 须小于 consumer）的职责归属

## 正确

```rust
// collect() — 外部排序一次，传入批量处理管道
let mut sorted: Vec<&dyn KeywordOptimizer> =
    self.keyword_optimizers.iter().map(|a| a.as_ref()).collect();
sorted.sort_by_key(|op| op.get_priority());
let injectors: Vec<&dyn KeywordInjector> =
    self.keyword_injectors.iter().map(|a| a.as_ref()).collect();

let processed = self
    .process_candidates_batch(raw, &sorted, &injectors)
    .await;

// process_candidates_batch() 内部直接复用已排序的 sorted
let derived_keywords = {
    let names: Vec<&str> = candidates.iter().map(|c| c.name.as_str()).collect();
    Self::apply_keyword_optimizers_batch(&names, sorted).await
};

// generate_keywords_for_name() — 调试路径，自行排序后调单条包装
let mut sorted: Vec<&dyn KeywordOptimizer> =
    self.keyword_optimizers.iter().map(|a| a.as_ref()).collect();
sorted.sort_by_key(|op| op.get_priority());
Self::apply_keyword_optimizers(name, &sorted).await
```

## 错误

```rust
// ❌ 在 apply_keyword_optimizers_batch / apply_keyword_optimizers 内部重新排序
async fn apply_keyword_optimizers_batch(
    names: &[&str],
    sorted: &[&dyn KeywordOptimizer],
) -> Vec<Vec<String>> {
    // ...内部又 sort 一次...
}

// ❌ 逐条在循环内排序并调用
for candidate in candidates.iter_mut() {
    let mut sorted: Vec<&dyn KeywordOptimizer> = ...;
    sorted.sort_by_key(|op| op.get_priority()); // 应提到批处理之外
    candidate.keywords = Self::apply_keyword_optimizers(&candidate.name, &sorted).await;
}
```
