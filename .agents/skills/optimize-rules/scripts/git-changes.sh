#!/bin/bash
# 识别近期的结构变更：优先找与远程默认分支的 merge-base → 显示分支全量变更；
# 找不到时（如无远程、无 origin）回退到最近 15 个提交。

echo "=== 近期提交上下文 ==="
git -c core.quotepath=false log --oneline -30

DEFAULT_BRANCH=$(git symbolic-ref --short refs/remotes/origin/HEAD 2>/dev/null | sed 's#^origin/##')
DEFAULT_BRANCH="${DEFAULT_BRANCH:-main}"
MERGE_BASE=""
for ref in "origin/$DEFAULT_BRANCH" "$DEFAULT_BRANCH"; do
  if git rev-parse --verify --quiet "$ref" >/dev/null 2>&1; then
    MERGE_BASE=$(git merge-base HEAD "$ref" 2>/dev/null || true)
    [ -n "$MERGE_BASE" ] && break
  fi
done

if [ -n "$MERGE_BASE" ]; then
  echo "=== 自分叉点 ($MERGE_BASE) 以来的文件变更 ==="
  git -c core.quotepath=false diff --stat "$MERGE_BASE"..HEAD
  echo "=== 自分叉点以来的提交 ==="
  git -c core.quotepath=false log --oneline "$MERGE_BASE"..HEAD
else
  echo "=== 最近 15 个提交的文件变更 ==="
  git -c core.quotepath=false diff --stat HEAD~15..HEAD
fi
