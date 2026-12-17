#!/usr/bin/env bash
# ============ 空荧酒馆后端线上部署脚本 ============
#
# 用法：
#   ./deploy.sh [tag]             # 默认 latest；可指定 sha-xxxxx / v1.2.3 回滚
#   ./deploy.sh [tag] --force     # 强制重建容器（即使镜像 digest 未变化）
#
# 环境变量：
#   ENV_FILE=path                 # .env 文件路径（默认脚本同目录 .env）
#   GHCR_USER / GHCR_TOKEN        # 私有仓库拉取凭证（公开仓库无需登录）
#
# 说明：
#   1. 总是先 docker pull（latest 保持最新；固定 tag 失败即中止）
#   2. 容器已健康且镜像 digest 未变化时跳过重建（--force 可强制）
#   3. 启动后等待健康检查（30 x 5s）；失败时输出日志并尝试回滚
#   4. 通过 IMAGE_TAG 把固定 tag 传给 compose（回滚/固定版本）
set -euo pipefail

cd "$(dirname "$0")"

TAG="${1:-latest}"
FORCE=0
if [[ "${2:-}" == "--force" ]]; then FORCE=1; fi
IMAGE="ghcr.io/kongying-tavern/genshin-cloud-rust:${TAG}"
ENV_FILE="${ENV_FILE:-.env}"
LAST_GOOD_FILE="/var/lib/genshin-cloud-deploy/last-good-tag"

if [[ ! -f "$ENV_FILE" ]]; then
  echo "[ERROR] 缺少 ${ENV_FILE}，请先 cp .env.example .env 并填写配置" >&2
  exit 1
fi

# 把本次部署的 tag 写回 .env 的 IMAGE_TAG（round-8 P3-09）：compose 的
# `${IMAGE_TAG:-latest}` 只在 .env 有值时才固定；否则任何后续的
# `docker compose up -d`（或容器被重建）都会静默回退到 :latest。只在服务
# 健康后调用——失败的那次部署不应把坏 tag 钉进配置。写回失败不中断部署。
persist_image_tag() {
  local tag="$1" safe
  safe="${tag//&/\\&}"; safe="${safe//|/\\|}"
  if grep -qE '^IMAGE_TAG=' "$ENV_FILE"; then
    sed -i -E "s|^IMAGE_TAG=.*|IMAGE_TAG=${safe}|" "$ENV_FILE" \
      || echo "[WARN] 写回 IMAGE_TAG 失败，请手动检查 ${ENV_FILE}" >&2
  else
    printf '\n# 由 deploy.sh 自动维护：当前运行的镜像 tag（手动 up 时据此固定版本）\nIMAGE_TAG=%s\n' "$tag" >> "$ENV_FILE" \
      || echo "[WARN] 写回 IMAGE_TAG 失败，请手动检查 ${ENV_FILE}" >&2
  fi
}

# 容器的健康状态（精确值：healthy / unhealthy / starting / 空）。
# 旧实现用 `grep -q healthy` 匹配 `docker compose ps` 的 STATUS 列，而
# `running (unhealthy)` 里同样含 `healthy` 子串——坏版本会被判为就绪。
container_health() {
  docker inspect --format '{{if .State.Health}}{{.State.Health.Status}}{{end}}' gcs-backend 2>/dev/null || true
}

if [[ -n "${GHCR_TOKEN:-}" ]]; then
  echo "[INFO] 登录 GHCR ..."
  echo "$GHCR_TOKEN" | docker login ghcr.io -u "${GHCR_USER:?GHCR_USER 未设置}" --password-stdin
fi

echo "[INFO] 拉取镜像 ${IMAGE} ..."
docker pull "$IMAGE" 2>&1 | tail -2

if [[ "$FORCE" != "1" ]] && docker compose ps -q gcs-backend >/dev/null 2>&1; then
  CUR_IMG_ID=$(docker inspect --format '{{.Image}}' gcs-backend 2>/dev/null || true)
  NEW_IMG_ID=$(docker inspect --format '{{.Id}}' "$IMAGE" 2>/dev/null || true)
  # 精确比对 .State.Health.Status：旧写法 `grep -q healthy` 会把 "unhealthy"
  # 也匹配成健康（子串），坏镜像据此被记为 last-good 并 exit 0。
  if [[ -n "$CUR_IMG_ID" && "$CUR_IMG_ID" == "$NEW_IMG_ID" ]] && [[ "$(container_health)" == "healthy" ]]; then
    echo "[INFO] 镜像 digest 未变化且服务健康，跳过重建。"
    persist_image_tag "$TAG"
    exit 0
  fi
fi

echo "[INFO] 部署 ${IMAGE} ..."
# 无论容器是否已存在、TAG 是否为 latest，都必须显式把本次的 TAG 传给 compose：
# compose 的 `${IMAGE_TAG:-latest}` 以 shell 环境优先、其次才是 .env。旧实现只在
# 「容器已存在且 TAG != latest」时传，另外两条路径跑的是 .env 里被 persist_image_tag
# 钉住的旧 tag 或 latest——实际容器与记录的版本不一致却报告成功（round-9 P2）。
if docker compose ps -q gcs-backend >/dev/null 2>&1; then
  # 已有容器：只重建 gcs-backend，带上固定 tag。
  IMAGE_TAG="$TAG" docker compose up -d --no-deps gcs-backend
else
  # 首次部署：整栈起，同样带上固定 tag。
  IMAGE_TAG="$TAG" docker compose up -d
fi

echo "[INFO] 等待健康检查 ..."
HOST_PORT="$(grep -E '^HOST_PORT=' "$ENV_FILE" | tail -n 1 | cut -d= -f2- | tr -d "\r\"'" | sed -E 's/^[[:space:]]+//; s/[[:space:]]+$//' || true)"
HOST_PORT="${HOST_PORT:-8101}"
case "$HOST_PORT" in
  # Any-interface binds (IPv4 `0.0.0.0:`, IPv6 `::` / `[::]`) are reachable on
  # loopback; print a loopback URL with the port (the last `:`-separated field).
  0.0.0.0:*|::*|"[::]:"*) ACCESS_URL="http://127.0.0.1:${HOST_PORT##*:}" ;;
  *:*)                     ACCESS_URL="http://${HOST_PORT}" ;;
  *)                       ACCESS_URL="http://127.0.0.1:${HOST_PORT}" ;;
esac
ok=0
for _ in $(seq 1 30); do
  if [[ "$(container_health)" == "healthy" ]]; then
    echo "[OK] gcs-backend 已就绪：${ACCESS_URL}"
    echo "     健康检查：curl -s ${ACCESS_URL}/.well-known/jwks.json"
    echo "     日志：docker compose logs -f gcs-backend"
    mkdir -p "$(dirname "$LAST_GOOD_FILE")" || echo "[WARN] 无法创建 $(dirname "$LAST_GOOD_FILE")" >&2
    echo "$TAG" > "$LAST_GOOD_FILE" || echo "[WARN] 写 last-good 失败，回滚基线未更新" >&2
    persist_image_tag "$TAG"
    ok=1
    break
  fi
  sleep 5
done

if [[ "$ok" != "1" ]]; then
  echo "[WARN] 健康检查超时，当前状态：" >&2
  docker compose ps >&2
  echo "--- gcs-backend 最近日志 ---" >&2
  docker compose logs --tail 30 gcs-backend >&2 || true
  LAST_GOOD="$(cat "$LAST_GOOD_FILE" 2>/dev/null || true)"
  if [[ -n "$LAST_GOOD" && "$LAST_GOOD" != "$TAG" ]]; then
    echo "[INFO] 回滚到上次可用版本 ${LAST_GOOD} ..." >&2
    docker pull "ghcr.io/kongying-tavern/genshin-cloud-rust:${LAST_GOOD}" >/dev/null 2>&1 || true
    IMAGE_TAG="$LAST_GOOD" docker compose up -d --no-deps gcs-backend >&2 || true
    persist_image_tag "$LAST_GOOD"
    echo "[WARN] 已尝试回滚，请人工确认。" >&2
  else
    echo "[WARN] 无可用回滚版本（首次部署或 latest 本身失败）。" >&2
  fi
  exit 1
fi
