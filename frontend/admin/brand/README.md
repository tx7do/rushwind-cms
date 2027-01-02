# 品牌覆写（admin 前端）

本目录是 `frontend/admin/` 快照**唯一被允许的**对上游偏离：

- `overlay/admin-react/` — logo / favicon 等二进制资产，同步后原样覆盖进快照。
  来源：rushwind-admin 仓 docs/brand 母版程序化生成的 RushWind 标（与 rushwind-admin 的 overlay 同源）。
- `apply-brand.sh` — 声明文件的品牌文案替换表（快照默认品牌字样 → RushWind / 锐风）。

登记的偏离面（admin-react）：

| 文件 | 改动 |
|------|------|
| `public/logo.png` / `public/favicon.ico` | RushWind 标 |
| `src/core/preferences/config/default.ts` | companyName / companySiteLink |
| `src/locales/*/_core/auth.json`（14 语） | 系统标题（GoWind Content Hub / 风行内容中枢 → RushWind Content Hub / 锐风内容中枢）/ 版权行（`{{year}}` 双花括号形） |
| `src/locales/*/_modules/backup.json`（14 语） | 备份档案说明文案的对象存储前缀（gowind-cms/ → rushwind-cms/） |
| `src/layouts/UserLayout/index.tsx` | 用户布局页眉字标（GOWIND → RUSHWIND） |
| `index.html` | meta keywords / author |
| `.env` / `.env.production` | 应用标题（2026-11 上游改名 GoWind Content Hub 后跟随）/ 命名空间 / 演示域名 |
| `src/pages/app/notification/channel/index.tsx` | 短信签名示例占位（2026-11 批次新增页面） |

2026-12 批次：上游 i18n 扩至 14 语并统一产品名为 GoWind Content Hub，上述
auth.json / backup.json 偏离面随之覆盖全部语言包；UserLayout 新增 HTML 字标
（GOWIND）纳入覆写。

设计注释中的「风行」为上游设计语言表述（非用户可见文案），保持上游原样以缩小偏离面。
CSS 设计 token（`--gowind-*-text` 等自定义属性名）、代码注释与登录页 SloganIcon
SVG（aria-label 内的上游设计资产，同既有登录页豁免先例）均为上游设计语言
/ 工程内部标识，保持上游原样。
