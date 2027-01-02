#!/usr/bin/env bash
# apply-brand.sh — 在 sync-frontend.sh 同步完上游后，为前台快照打 RushWind 品牌覆写：
#   1. overlay/<frontend>/ 树原样覆盖到快照（logo / favicon）
#   2. 对声明文件做品牌文案替换（GoWind / 风行 → RushWind / 锐风）
# 品牌覆写是快照**唯一被允许的**对上游偏离：全部改动必须收在本目录内，
# 新增偏离时同步更新 overlay/<frontend>/ 与下方替换表，并在 brand/README.md 登记。
set -euo pipefail

FRONTEND="${1:?usage: apply-brand.sh <react|vue|taro|flutter_app> <snapshot-dir>}"
DST="${2:?usage: apply-brand.sh <react|vue|taro|flutter_app> <snapshot-dir>}"
HERE="$(cd "$(dirname "$0")" && pwd)"
OVERLAY="$HERE/overlay/$FRONTEND"

# 1) overlay 覆盖（flutter_app 无二进制覆写——启动器图标在原生工程里，字符串走替换表）
if [[ -d "$OVERLAY" ]]; then
  (cd "$OVERLAY" && find . -type f -print0) | while IFS= read -r -d '' f; do
    rel="${f#./}"
    mkdir -p "$DST/$(dirname "$rel")"
    cp "$OVERLAY/$rel" "$DST/$rel"
  done
fi

# 2) 品牌文案替换（逐条显式声明，不做全局盲替换；设计注释中的「风行」为
#    上游设计语言表述，非用户可见文案，保持上游原样以缩小偏离面）
replace() {
  local file="$1"
  shift
  sed -i "$@" "$DST/$file"
}

case "$FRONTEND" in
  react)
    replace src/core/preferences/config/default.ts \
      -e "s/name: 'GoWind CMS'/name: 'RushWind CMS'/" \
      -e "s/title: 'GoWind Content Hub'/title: 'RushWind Content Hub'/" \
      -e "s/companyName: 'GoWind'/companyName: 'RushWind'/" \
      -e "s|companySiteLink: 'https://www.gowind.cloud'|companySiteLink: 'https://github.com/tx7do/rushwind'|"

    replace src/config/env.ts \
      -e "s/'GoWind Content Hub'/'RushWind Content Hub'/"

    replace src/app/page.tsx \
      -e 's/GoWind CMS/RushWind CMS/'

    replace 'src/app/[locale]/post/detail/client-page.tsx' \
      -e 's/GoWind Content Hub/RushWind Content Hub/'

    replace 'src/app/[locale]/page/detail/client-page.tsx' \
      -e 's/GoWind Content Hub/RushWind Content Hub/'

    replace src/store/core/access/store.ts \
      -e "s/const appNamespace = 'gowind'/const appNamespace = 'rushwind'/"

    replace .env.development \
      -e "s/NEXT_PUBLIC_APP_TITLE='GoWind Content Hub'/NEXT_PUBLIC_APP_TITLE='RushWind Content Hub'/"

    replace .env.production \
      -e "s/NEXT_PUBLIC_APP_TITLE='GoWind Content Hub'/NEXT_PUBLIC_APP_TITLE='RushWind Content Hub'/" \
      -e 's|api.cms.gowind.cloud|api.cms.rushwind.cloud|'

    # messages 层：14 语言包（2026-12 批次：i18n 扩至 14 语 + 产品名归一
    # GoWind Content Hub）。逐文件显式声明，g 全局仅限品牌串、栈名与域名本身。
    for loc in ar-SA de-DE en-US es-ES fr-FR id-ID ja-JP ko-KR pt-BR ru-RU th-TH vi-VN zh-CN zh-TW; do
      replace "messages/$loc/app.json" \
        -e 's/GoWind Content Hub/RushWind Content Hub/g' \
        -e 's/风行内容中台/锐风内容中台/g'

      replace "messages/$loc/authentication.json" \
        -e 's/GoWind Content Hub/RushWind Content Hub/g' \
        -e 's/风行内容中台/锐风内容中台/g'

      replace "messages/$loc/page.json" \
        -e 's/Go + React/Rust + React/g' \
        -e 's/GoWind Content Hub/RushWind Content Hub/g' \
        -e 's/风行内容中台/锐风内容中台/g' \
        -e 's/gowind\.cloud/rushwind.cloud/g'

      replace "messages/$loc/ui.json" \
        -e 's/© 2026 GoWind Team/© 2026 RushWind Team/g' \
        -e 's/© 2026 GoWind-Team/© 2026 RushWind-Team/g' \
        -e 's/© 2026 Tim GoWind/© 2026 Tim RushWind/g' \
        -e 's/© 2026 Equipe GoWind/© 2026 Equipe RushWind/g' \
        -e 's/© 2026 Команда GoWind/© 2026 Команда RushWind/g'
    done
    ;;

  vue)
    replace app/core/preferences/config/default.ts \
      -e 's/name: "GoWind CMS"/name: "RushWind CMS"/' \
      -e 's/title: "GoWind Content Hub"/title: "RushWind Content Hub"/' \
      -e 's/companyName: "GoWind"/companyName: "RushWind"/' \
      -e 's|companySiteLink: "https://www.gowind.cloud"|companySiteLink: "https://github.com/tx7do/rushwind"|'

    replace app/constants/core.ts \
      -e "s/export const APP_NAMESPACE = 'gowind'/export const APP_NAMESPACE = 'rushwind'/"

    replace app/plugins/preferences.ts \
      -e "s/'gowind-cms:preferences'/'rushwind-cms:preferences'/" \
      -e "s/'gowind-cms:app-locale'/'rushwind-cms:app-locale'/" \
      -e "s/namespace: 'gowind-cms'/namespace: 'rushwind-cms'/"

    replace nuxt.config.ts \
      -e "s/'GoWind Content Hub'/'RushWind Content Hub'/"

    # messages 层（15 语言包：遗留 ar + 14 语，2026-12 批次 i18n 扩张）：
    # 品牌名、关于/特性/CTA 文案、联系邮箱、技术栈名。逐文件显式声明，
    # g 全局仅限品牌串、栈名与域名本身。
    for loc in ar ar-SA de-DE en-US es-ES fr-FR id-ID ja-JP ko-KR pt-BR ru-RU th-TH vi-VN zh-CN zh-TW; do
      replace "locales/$loc/authentication.json" \
        -e 's/GoWind Content Hub/RushWind Content Hub/g' \
        -e 's/风行内容中台/锐风内容中台/g'
      replace "locales/$loc/ui.json" \
        -e 's/© 2026 GoWind Team/© 2026 RushWind Team/g' \
        -e 's/© 2026 GoWind-Team/© 2026 RushWind-Team/g' \
        -e 's/© 2026 Tim GoWind/© 2026 Tim RushWind/g' \
        -e 's/© 2026 Equipe GoWind/© 2026 Equipe RushWind/g' \
        -e 's/© 2026 Команда GoWind/© 2026 Команда RushWind/g'
      replace "locales/$loc/page.json" \
        -e 's/Go + Vue/Rust + Vue/g' \
        -e 's/GoWind Content Hub/RushWind Content Hub/g' \
        -e 's/风行内容中台/锐风内容中台/g' \
        -e 's/gowind\.cloud/rushwind.cloud/g'
      replace "locales/$loc/app.json" \
        -e 's/GoWind Content Hub/RushWind Content Hub/g' \
        -e 's/风行内容中台/锐风内容中台/g'
    done
    ;;

  taro)
    replace src/index.html \
      -e 's/<title>GoWind CMS<\/title>/<title>RushWind CMS<\/title>/' \
      -e 's/<title>GoWind Content Hub<\/title>/<title>RushWind Content Hub<\/title>/'

    replace src/app.config.ts \
      -e "s/navigationBarTitleText: 'GoWind CMS'/navigationBarTitleText: 'RushWind CMS'/" \
      -e "s/navigationBarTitleText: 'GoWind Content Hub'/navigationBarTitleText: 'RushWind Content Hub'/"

    replace src/core/preferences/config/default.ts \
      -e "s/name: 'GoWind CMS'/name: 'RushWind CMS'/" \
      -e "s/name: '风行教育'/name: '锐风教育'/" \
      -e "s/title: 'GoWind Content Hub'/title: 'RushWind Content Hub'/" \
      -e "s/title: '风行教育'/title: '锐风教育'/" \
      -e "s/companyName: 'GoWind'/companyName: 'RushWind'/" \
      -e "s|companySiteLink: 'https://www.gowind.cloud'|companySiteLink: 'https://github.com/tx7do/rushwind'|"

    replace src/config/env.ts \
      -e "s/'GoWind Content Hub'/'RushWind Content Hub'/"

    replace src/store/core/access/store.ts \
      -e "s/name: 'gowind-access-storage'/name: 'rushwind-access-storage'/"

    # 工程面（2026-11 批次：产品名归一 GoWind Content Hub）。
    replace .env.development \
      -e 's/TARO_APP_NAMESPACE=gowind-cms-app/TARO_APP_NAMESPACE=rushwind-cms-app/' \
      -e "s/TARO_APP_TITLE='GoWind Content Hub'/TARO_APP_TITLE='RushWind Content Hub'/" \
      -e 's|gowind\.cloud|rushwind.cloud|g'
    replace .env.production \
      -e 's/TARO_APP_NAMESPACE=gowind-cms-app/TARO_APP_NAMESPACE=rushwind-cms-app/' \
      -e "s/TARO_APP_TITLE='GoWind Content Hub'/TARO_APP_TITLE='RushWind Content Hub'/" \
      -e 's|gowind\.cloud|rushwind.cloud|g'
    replace project.config.json \
      -e 's/GoWind Content Hub/RushWind Content Hub/g'
    replace package.json \
      -e 's/GoWind Content Hub/RushWind Content Hub/g'
    replace config/index.ts \
      -e "s/'gowind-cms-app'/'rushwind-cms-app'/"

    # messages 层：14 语言包（2026-12 批次 i18n 扩张）。
    for loc in ar-SA de-DE en-US es-ES fr-FR id-ID ja-JP ko-KR pt-BR ru-RU th-TH vi-VN zh-CN zh-TW; do
      replace "messages/$loc/authentication.json" \
        -e 's/GoWind Content Hub/RushWind Content Hub/g' \
        -e 's/风行内容中台/锐风内容中台/g'
      replace "messages/$loc/ui.json" \
        -e 's/© 2026 GoWind Team/© 2026 RushWind Team/g' \
        -e 's/© 2026 GoWind-Team/© 2026 RushWind-Team/g' \
        -e 's/© 2026 Tim GoWind/© 2026 Tim RushWind/g' \
        -e 's/© 2026 Equipe GoWind/© 2026 Equipe RushWind/g' \
        -e 's/© 2026 Команда GoWind/© 2026 Команда RushWind/g'
      replace "messages/$loc/page.json" \
        -e 's/Go + Taro/Rust + Taro/g' \
        -e 's/GoWind Content Hub/RushWind Content Hub/g' \
        -e 's/风行内容中台/锐风内容中台/g' \
        -e 's/gowind\.cloud/rushwind.cloud/g'
      replace "messages/$loc/app.json" \
        -e 's/GoWind Content Hub/RushWind Content Hub/g' \
        -e 's/风行内容中台/锐风内容中台/g'
    done
    ;;

  flutter_app)
    # l10n 源（arb）与生成物（generated/）都随快照字节冻结——两边同步替换，
    # 保持 flutter gen-l10n 语义一致（2026-12 批次：语言包扩至 14 语）。
    for loc in ar_SA de_DE en_US es_ES fr_FR id_ID ja_JP ko_KR pt_BR ru_RU th_TH vi_VN zh_CN zh_TW; do
      replace "lib/l10n/intl_${loc}.arb" \
        -e 's/GoWind CMS/RushWind CMS/g' \
        -e 's/gowind\.dev/rushwind.dev/g'

      replace "lib/generated/intl/messages_${loc}.dart" \
        -e 's/GoWind CMS/RushWind CMS/g' \
        -e 's/gowind\.dev/rushwind.dev/g'
    done

    replace lib/generated/l10n.dart \
      -e 's/GoWind CMS/RushWind CMS/g' \
      -e 's/gowind\.dev/rushwind.dev/g'

    # 工程面（2026-11 批次：产品名归一 GoWind Content Hub）。
    replace .env \
      -e 's|flutter\.cms\.gowind\.cloud|flutter.cms.rushwind.cloud|g'
    replace web/index.html \
      -e 's/GoWind Content Hub/RushWind Content Hub/g'
    replace android/app/src/main/AndroidManifest.xml \
      -e 's/android:label="GoWind Content Hub"/android:label="RushWind Content Hub"/'
    replace ios/Runner/Info.plist \
      -e 's/<string>GoWind Content Hub<\/string>/<string>RushWind Content Hub<\/string>/g'
    ;;

  *)
    echo "ERROR: no brand rules for frontend '$FRONTEND'" >&2
    exit 1
    ;;
esac

echo "brand overlay applied ($FRONTEND) -> $DST"
