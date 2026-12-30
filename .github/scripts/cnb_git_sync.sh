#!/usr/bin/env bash
# CNB 产物镜像 Git 同步辅助脚本（供 release.yml 与 sync-cnb.yml 共用单一权威实现）。
#
# 子命令：
#   ensure-branch <repo> <branch>
#     精确校验远端锚点分支是否存在：仅当 `git ls-remote --exit-code` 明确返回 2 时才初始化
#     极简锚点分支；遇到网络/连接/鉴权错误（如退出码 128 或超时 124）时绝不误判为缺分支，
#     而是打印真实错误并按指数退避重试。
#   publish-manifest <repo> <branch> <manifest_path> <tag>
#     浅克隆锚点分支并将新的 `latest.json` 原子提交推送到 CNB Raw 通道（带超时与退避重试）。

set -euo pipefail

MAX_ATTEMPTS="${CNB_GIT_MAX_ATTEMPTS:-4}"
OP_TIMEOUT_SECS="${CNB_GIT_TIMEOUT_SECS:-45}"

setup_git_auth() {
  if [ -z "${CNB_TOKEN:-}" ]; then
    echo "::error::缺少环境变量 CNB_TOKEN" >&2
    exit 1
  fi
  CNB_USER="${CNB_USERNAME:-cnb}"
  local tmp_base="${RUNNER_TEMP:-/tmp}"
  local askpass="${tmp_base}/cnb-askpass"
  printf '%s\n' \
    '#!/bin/sh' \
    'case "$1" in *Username*) printf "%s\n" "$CNB_USER" ;; *) printf "%s\n" "$CNB_TOKEN" ;; esac' \
    > "$askpass"
  chmod 700 "$askpass"
  export CNB_USER
  export GIT_ASKPASS="$askpass"
  export GIT_TERMINAL_PROMPT=0
}

# 运行一次轻量级 HTTPS 连通性预检，记录解析地址与状态以便定位跨洋机房路由异常。
preflight_cnb_connectivity() {
  echo "检查 CNB 连通性（cnb.cool / api.cnb.cool）…"
  if command -v getent >/dev/null 2>&1; then
    getent ahosts cnb.cool 2>/dev/null | awk '{print "  DNS cnb.cool -> " $1}' | sort -u || true
  fi
  if command -v curl >/dev/null 2>&1; then
    local code
    if code="$(curl -4 -sS -o /dev/null -w '%{http_code} (ip=%{remote_ip}, connect=%{time_connect}s)' --connect-timeout 10 --max-time 15 https://cnb.cool 2>&1)"; then
      echo "  IPv4 探测 cnb.cool: HTTP ${code}"
    else
      echo "::warning::IPv4 探测 cnb.cool 失败: ${code}"
    fi
  fi
}

# 统一 Git 网络参数包装：强制 HTTP/1.1 与低速中断，并经 timeout 兜底防止 135s 级内核 SYN 干等。
git_net() {
  timeout --kill-after=10 "${OP_TIMEOUT_SECS}" \
    git \
      -c http.version=HTTP/1.1 \
      -c http.lowSpeedLimit=1024 \
      -c http.lowSpeedTime=25 \
      -c http.postBuffer=524288000 \
      "$@"
}

# 退避重试通用封装：用于明确可幂等重试的 Git 远端命令（clone / push）。
retry_git_net() {
  local desc="$1"
  shift
  local attempt=1
  local rc=0
  while [ "$attempt" -le "$MAX_ATTEMPTS" ]; do
    set +e
    git_net "$@"
    rc=$?
    set -e
    if [ "$rc" -eq 0 ]; then
      return 0
    fi
    if [ "$attempt" -lt "$MAX_ATTEMPTS" ]; then
      local wait_secs=$((attempt * 5))
      echo "::warning::${desc} 失败 (exit=${rc})，${wait_secs}s 后重试 (${attempt}/${MAX_ATTEMPTS})…" >&2
      sleep "$wait_secs"
    fi
    attempt=$((attempt + 1))
  done
  echo "::error::${desc} 连续 ${MAX_ATTEMPTS} 次失败 (last exit=${rc})" >&2
  return "$rc"
}

cmd_ensure_branch() {
  local repo="$1"
  local branch="$2"
  local repo_url="https://cnb.cool/${repo}.git"

  setup_git_auth
  preflight_cnb_connectivity

  local attempt=1
  local rc=0
  local output=""
  while [ "$attempt" -le "$MAX_ATTEMPTS" ]; do
    set +e
    output="$(git_net ls-remote --exit-code --heads "$repo_url" "$branch" 2>&1)"
    rc=$?
    set -e

    if [ "$rc" -eq 0 ]; then
      echo "CNB 镜像锚点分支 ${branch} 已存在：${output}"
      return 0
    fi
    if [ "$rc" -eq 2 ]; then
      # 仅退出码严格为 2 时才表示远端可达且目标分支确实不存在。
      break
    fi

    echo "::warning::检查 CNB 分支 ${branch} 失败 (exit=${rc}): ${output}" >&2
    if [ "$attempt" -lt "$MAX_ATTEMPTS" ]; then
      local wait_secs=$((attempt * 5))
      echo "等待 ${wait_secs}s 后重试 (${attempt}/${MAX_ATTEMPTS})…" >&2
      sleep "$wait_secs"
    fi
    attempt=$((attempt + 1))
  done

  if [ "$rc" -ne 2 ]; then
    echo "::error::无法连接 CNB 仓库 ${repo_url} 以确认 ${branch} 分支状态 (last exit=${rc})；中止初始化以免误覆盖远端历史。" >&2
    return "$rc"
  fi

  echo "CNB 镜像仓库确实缺少 ${branch} 分支，初始化极简产物镜像锚点分支（不含源码）…"
  local tmp_base="${RUNNER_TEMP:-/tmp}"
  local init_dir="${tmp_base}/cnb-init"
  rm -rf "$init_dir"
  git init -b "$branch" "$init_dir"
  git -C "$init_dir" config user.name "hare-release-bot"
  git -C "$init_dir" config user.email "hare-release-bot@users.noreply.github.com"
  cat > "${init_dir}/README.md" <<'EOF'
# Hare Release Mirror

本仓库仅作为 [1gcat/Hare](https://github.com/1gcat/Hare) 的发版产物与更新清单镜像，不同步源码。
EOF
  git -C "$init_dir" add README.md
  git -C "$init_dir" commit -m "chore: initialize release mirror branch"
  retry_git_net "推送 CNB 锚点分支 ${branch}" \
    -C "$init_dir" push "$repo_url" "HEAD:refs/heads/${branch}"
}

cmd_publish_manifest() {
  local repo="$1"
  local branch="$2"
  local manifest_path="$3"
  local tag="$4"
  local repo_url="https://cnb.cool/${repo}.git"

  if [ ! -f "$manifest_path" ]; then
    echo "::error::未找到待发布的更新清单文件: ${manifest_path}" >&2
    exit 1
  fi

  setup_git_auth

  local tmp_base="${RUNNER_TEMP:-/tmp}"
  local mirror_dir="${tmp_base}/cnb-mirror"
  rm -rf "$mirror_dir"
  retry_git_net "克隆 CNB 镜像分支 ${branch}" \
    clone --depth=1 --branch "$branch" "$repo_url" "$mirror_dir"

  cp "$manifest_path" "${mirror_dir}/latest.json"
  git -C "$mirror_dir" config user.name "hare-release-bot"
  git -C "$mirror_dir" config user.email "hare-release-bot@users.noreply.github.com"
  git -C "$mirror_dir" add latest.json
  if ! git -C "$mirror_dir" diff --cached --quiet; then
    git -C "$mirror_dir" commit -m "chore(release): update latest.json for ${tag}"
    retry_git_net "推送 CNB latest.json (${tag})" \
      -C "$mirror_dir" push "$repo_url" "HEAD:refs/heads/${branch}"
  else
    echo "CNB latest.json 无变化，跳过提交"
  fi
}

main() {
  local subcmd="${1:-}"
  shift || true
  case "$subcmd" in
    ensure-branch)
      if [ "$#" -ne 2 ]; then
        echo "用法: $0 ensure-branch <repo> <branch>" >&2
        exit 2
      fi
      cmd_ensure_branch "$1" "$2"
      ;;
    publish-manifest)
      if [ "$#" -ne 4 ]; then
        echo "用法: $0 publish-manifest <repo> <branch> <manifest_path> <tag>" >&2
        exit 2
      fi
      cmd_publish_manifest "$1" "$2" "$3" "$4"
      ;;
    *)
      echo "未知子命令: ${subcmd}（支持 ensure-branch / publish-manifest）" >&2
      exit 2
      ;;
  esac
}

main "$@"
