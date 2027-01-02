#!/usr/bin/env bash
# apply-brand.sh — 在 sync-frontend.sh 同步完上游后，为快照打 RushWind 品牌覆写：
#   1. overlay/<frontend>/ 树原样覆盖到快照（logo / favicon）
#   2. 对声明文件做品牌文案替换（GoWind / 风行 → RushWind / 锐风）
# 品牌覆写是快照**唯一被允许的**对上游偏离：全部改动必须收在本目录内，
# 新增偏离时同步更新 overlay/<frontend>/ 与下方替换表，并在 brand/README.md 登记。
set -euo pipefail

FRONTEND="${1:?usage: apply-brand.sh <admin-react> <snapshot-dir>}"
DST="${2:?usage: apply-brand.sh <admin-react> <snapshot-dir>}"
HERE="$(cd "$(dirname "$0")" && pwd)"
OVERLAY="$HERE/overlay/$FRONTEND"

# 1) overlay 覆盖
if [[ ! -d "$OVERLAY" ]]; then
  echo "ERROR: no brand overlay for frontend '$FRONTEND': $OVERLAY" >&2
  exit 1
fi
(cd "$OVERLAY" && find . -type f -print0) | while IFS= read -r -d '' f; do
  rel="${f#./}"
  mkdir -p "$DST/$(dirname "$rel")"
  cp "$OVERLAY/$rel" "$DST/$rel"
done

# 2) 品牌文案替换（逐条显式声明，不做全局盲替换；设计注释中的「风行」为
#    上游设计语言表述，非用户可见文案，保持上游原样以缩小偏离面）
replace() {
  local file="$1"
  shift
  sed -i "$@" "$DST/$file"
}

case "$FRONTEND" in
  admin-react)
    replace src/core/preferences/config/default.ts \
      -e 's/companyName: "GoWind"/companyName: "RushWind"/' \
      -e 's|companySiteLink: "https://www.gowind.cloud"|companySiteLink: "https://github.com/tx7do/rushwind"|'

    # 认证页系统标题与版权行（2026-12 批次：i18n 扩至 14 语 + 产品名归一
    # GoWind Content Hub；zh-CN 标题上游改为「风行内容中枢」）。
    for loc in ar-SA de-DE en-US es-ES fr-FR id-ID ja-JP ko-KR pt-BR ru-RU th-TH vi-VN zh-CN zh-TW; do
      replace "src/locales/$loc/_core/auth.json" \
        -e 's/GoWind Content Hub/RushWind Content Hub/g' \
        -e 's/风行内容中枢/锐风内容中枢/g' \
        -e 's/© {{year}} GoWind/© {{year}} RushWind/g'
    done

    # 备份档案页说明文案中的对象存储前缀（用户可见，2026-12 批次新增；
    # 命名空间随 .env 的 gowind-cms → rushwind-cms 口径统一）。
    for loc in ar-SA de-DE en-US es-ES fr-FR id-ID ja-JP ko-KR pt-BR ru-RU th-TH vi-VN zh-CN zh-TW; do
      replace "src/locales/$loc/_modules/backup.json" \
        -e 's|gowind-cms/|rushwind-cms/|g'
    done

    # 用户布局页眉字标（用户可见 HTML 字标，2026-12 批次新增）。
    replace src/layouts/UserLayout/index.tsx \
      -e 's/>GOWIND</>RUSHWIND</'

    replace index.html \
      -e 's/content="GoWind CMS React AntD Vite"/content="RushWind CMS React AntD Vite"/' \
      -e 's/name="author" content="GoWind"/name="author" content="RushWind"/'

    replace .env \
      -e 's/VITE_APP_TITLE="GoWind CMS Admin"/VITE_APP_TITLE="RushWind CMS Admin"/' \
      -e 's/VITE_APP_TITLE="GoWind Content Hub"/VITE_APP_TITLE="RushWind Content Hub"/' \
      -e 's/VITE_APP_NAMESPACE="gowind-cms"/VITE_APP_NAMESPACE="rushwind-cms"/'

    replace .env.production \
      -e 's|api.demo.admin.gowind.cloud|api.demo.admin.rushwind.cloud|' \
      -e 's|sse.demo.admin.gowind.cloud|sse.demo.admin.rushwind.cloud|'

    # 通知渠道表单的示例签名占位（用户可见，2026-11 批次新增页面）。
    replace src/pages/app/notification/channel/index.tsx \
      -e 's/placeholder="GoWind"/placeholder="RushWind"/'
    ;;
  *)
    echo "ERROR: no brand rules for frontend '$FRONTEND'" >&2
    exit 1
    ;;
esac

echo "brand overlay applied ($FRONTEND) -> $DST"
