//! The derived-permission sync (SyncPermissions): the enabled menu set
//! becomes groups + permissions, the api registry appends its own
//! resource:action codes, and the permission rows land by a **MERGE
//! over the natural key `code`** — existing rows update in place (id
//! preserved, so role grants and api/menu bindings don't drift; a
//! manually-disabled status is left untouched), missing codes insert,
//! and biz rows the derivation no longer produces get deleted with
//! their bindings cascade-cleaned. The group rows carry no grant
//! references and keep their rebuild semantics. The menu→code
//! conversion and the group construction walk the reference's
//! converters line by line.

use std::collections::{HashMap, HashSet};

use sea_orm::{DatabaseConnection, Set};
use tonic::Status;

use crate::state::bad;
use store::entities::{sys_menus, sys_permission_groups, sys_permissions};

/// constants.UncategorizedPermissionGroup
const UNCATEGORIZED: &str = "uncategorized";
/// constants.DefaultBizPermissionModule
const DEFAULT_MODULE: &str = "biz";

struct PermDraft {
    name: String,
    code: String,
    menu_ids: Vec<i64>,
    api_ids: Vec<i64>,
    group_id: Option<i64>,
}

/// module → perm 下标（保持插入序，供组回填与前缀归属判定）
fn map_entry<'a>(map: &'a mut Vec<(String, Vec<usize>)>, module: &str) -> &'a mut Vec<usize> {
    if let Some(pos) = map.iter().position(|(m, _)| m == module) {
        return &mut map[pos].1;
    }
    map.push((module.to_string(), Vec::new()));
    &mut map.last_mut().expect("just pushed").1
}

pub async fn sync_permissions(
    db: &DatabaseConnection,
    operator_id: Option<i64>,
) -> Result<(), Status> {
    let operator = operator_id;

    // 输入：启用菜单集（id 降序基序 → 稳定按 parent_id 升序）
    let mut menus = menu_repo::menus_enabled_desc(db).await?;
    compose_menu_paths(&mut menus);
    menus.sort_by_key(|m| m.parent_id.unwrap_or(0));

    // 未分类组打头；目录菜单升级为权限组；每个菜单落一个权限
    let mut groups: Vec<(String, String, i64)> = Vec::new(); // (name, module, sort_order)
    groups.push(("未分类".to_string(), UNCATEGORIZED.to_string(), 1));
    let mut perms: Vec<PermDraft> = Vec::new();
    let mut map_permissions: Vec<(String, Vec<usize>)> = Vec::new();

    for menu in &menus {
        let title = menu.name.clone().unwrap_or_default();
        let full_path = menu.path.clone().unwrap_or_default();
        let menu_type = menu.r#type.as_deref().unwrap_or("MENU");
        let Some(code) = convert_menu_code(&full_path, &title, menu_type) else {
            continue;
        };
        let module = menu_path_to_module_name(&full_path);

        // 以目录类型的菜单作为权限组
        if menu_type == "CATALOG" {
            groups.push((title.clone(), module.clone(), groups.len() as i64 + 1));
        }

        perms.push(PermDraft {
            name: title,
            code,
            menu_ids: vec![menu.id],
            api_ids: Vec::new(),
            group_id: None,
        });
        map_entry(&mut map_permissions, &module).push(perms.len() - 1);
    }

    // 为权限追加对应的 API 资源 ID 列表
    append_apis(db, &mut perms, &mut map_permissions).await?;

    // 分组行无授权绑定引用：保持重建语义（先重建分组，派生权限挂新组 id）
    permission_group_repo::truncate_biz_groups(db).await?;
    if groups.is_empty() {
        return Err(bad("invalid parameter"));
    }
    let group_rows = permission_group_repo::insert_permission_groups_bulk(
        db,
        groups
            .into_iter()
            .map(
                |(name, module, sort_order)| sys_permission_groups::ActiveModel {
                    name: Set(name),
                    module: Set(Some(module)),
                    status: Set("ON".to_string()),
                    sort_order: Set(Some(sort_order)),
                    created_by: Set(operator),
                    created_at: Set(Some(store::now())),
                    ..Default::default()
                },
            )
            .collect(),
    )
    .await?;

    // 为权限分配权限组 ID
    for pg in &group_rows {
        let module = pg.module.as_deref().unwrap_or_default();
        if let Some((_, idxs)) = map_permissions.iter().find(|(m, _)| m == module) {
            for &i in idxs {
                perms[i].group_id = Some(pg.id);
            }
        }
    }
    if perms.is_empty() {
        return Err(bad("invalid parameter"));
    }

    // —— MERGE 分段：按 code 对齐派生集与库存 ——
    // 基线：库存全部业务权限（code 非空且非 sys: 前缀）。
    let existing = permission_repo::list_biz_permissions(db).await?;
    let existing_by_code: HashMap<&str, &sys_permissions::Model> =
        existing.iter().map(|p| (p.code.as_str(), p)).collect();

    // 更新段：code 已存在 → 原位更新（保 id + 不触碰 status）+ 按派生集
    // 整体替换接口/菜单绑定；merge_hit 记录已消化码：插入段与删除段都以
    // 它判定。
    let mut merge_hit: HashSet<&str> = HashSet::new();
    for p in &perms {
        let Some(exist) = existing_by_code.get(p.code.as_str()) else {
            continue;
        };
        permission_repo::update_for_sync(db, exist.id, Some(p.name.clone()), p.group_id).await?;
        permission_api_repo::replace_permission_apis(db, exist.id, &p.api_ids).await?;
        permission_menu_repo::replace_permission_menus(db, exist.id, &p.menu_ids).await?;
        merge_hit.insert(exist.code.as_str());
    }

    // 插入段：派生集有、库没有
    let to_insert: Vec<sys_permissions::ActiveModel> = perms
        .iter()
        .filter(|p| !merge_hit.contains(p.code.as_str()))
        .map(|p| sys_permissions::ActiveModel {
            name: Set(p.name.clone()),
            code: Set(p.code.clone()),
            status: Set("ON".to_string()),
            group_id: Set(p.group_id),
            tenant_id: Set(Some(0)),
            created_by: Set(operator),
            created_at: Set(Some(store::now())),
            ..Default::default()
        })
        .collect();
    let perm_rows = if to_insert.is_empty() {
        Vec::new()
    } else {
        permission_repo::insert_permissions_bulk(db, to_insert).await?
    };

    // 插入段的绑定分配（更新段的绑定已在原位替换）
    for (p, row) in perms
        .iter()
        .filter(|p| !merge_hit.contains(p.code.as_str()))
        .zip(&perm_rows)
    {
        if !p.api_ids.is_empty() {
            permission_api_repo::assign_permission_apis(db, row.id, &p.api_ids).await?;
        }
        if !p.menu_ids.is_empty() {
            permission_menu_repo::assign_permission_menus(db, row.id, &p.menu_ids).await?;
        }
    }

    // 删除段：库有、派生集没有 → 删行并级联清角色授权/接口/菜单绑定。
    // 放最后：中途失败残留的是"本该删的旧码"，重跑同步即自愈，好过删多了。
    let gone_ids: Vec<i64> = existing
        .iter()
        .filter(|p| !merge_hit.contains(p.code.as_str()))
        .map(|p| p.id)
        .collect();
    permission_repo::delete_by_ids_cascade(db, &gone_ids).await?;

    Ok(())
}

/// appendAPis：启用 API 按 module/path/operation 排序后折叠为
/// resource:action code；既有权限按 code 吸收 API，剩余 code 生成
/// 新权限（挂到 code 前缀命中的模块，否则未分类）。
async fn append_apis(
    db: &DatabaseConnection,
    perms: &mut Vec<PermDraft>,
    map_permissions: &mut Vec<(String, Vec<usize>)>,
) -> Result<(), Status> {
    let mut apis = api_repo::apis_enabled_by_operation(db).await?;
    apis.sort_by(|a, b| {
        a.module
            .as_deref()
            .unwrap_or_default()
            .cmp(b.module.as_deref().unwrap_or_default())
            .then_with(|| {
                b.path
                    .as_deref()
                    .unwrap_or_default()
                    .cmp(a.path.as_deref().unwrap_or_default())
            })
            .then_with(|| {
                b.operation
                    .as_deref()
                    .unwrap_or_default()
                    .cmp(a.operation.as_deref().unwrap_or_default())
            })
    });

    struct ModuleApis {
        module: String,
        apis: Vec<i64>,
    }
    let mut codes: Vec<(String, ModuleApis)> = Vec::new();

    for api in &apis {
        let code = convert_api_code_by_path(
            api.method.as_deref().unwrap_or_default(),
            api.path.as_deref().unwrap_or_default(),
        );
        if code.is_empty() {
            continue;
        }
        if let Some((_, entry)) = codes.iter_mut().find(|(c, _)| *c == code) {
            entry.apis.push(api.id);
            continue;
        }
        let mut module = String::new();
        'outer: for (m, idxs) in map_permissions.iter() {
            for &i in idxs {
                let code1_prefix = perms[i].code.split(':').next().unwrap_or_default();
                let code2_prefix = code.split(':').next().unwrap_or_default();
                if code2_prefix.starts_with(code1_prefix) {
                    module = m.clone();
                    break 'outer;
                }
            }
        }
        if module.is_empty() {
            module = UNCATEGORIZED.to_string();
        }
        codes.push((
            code,
            ModuleApis {
                module,
                apis: vec![api.id],
            },
        ));
    }

    for p in perms.iter_mut() {
        if let Some(pos) = codes.iter().position(|(c, _)| *c == p.code) {
            let (_, entry) = codes.remove(pos);
            p.api_ids.extend(entry.apis);
        }
    }

    for (code, entry) in codes {
        let name = pascal_case(&code.replace(':', "_"));
        perms.push(PermDraft {
            name,
            code,
            menu_ids: Vec::new(),
            api_ids: entry.apis,
            group_id: None,
        });
        map_entry(map_permissions, &entry.module).push(perms.len() - 1);
    }

    Ok(())
}

// ── MenuPermissionConverter ─────────────────────────────────────

/// ComposeMenuPaths：递归拼接每个菜单的完整 path 写回（含环检测、
/// 父节点缺失回退）。
fn compose_menu_paths(menus: &mut [sys_menus::Model]) {
    let lookup: HashMap<i64, (i64, String)> = menus
        .iter()
        .map(|m| {
            (
                m.id,
                (m.parent_id.unwrap_or(0), m.path.clone().unwrap_or_default()),
            )
        })
        .collect();
    let mut memo: HashMap<i64, String> = HashMap::new();
    for m in menus.iter_mut() {
        let mut seen = HashSet::new();
        let full = compute_menu_path(m.id, &lookup, &mut memo, &mut seen);
        m.path = Some(full);
    }
}

fn compute_menu_path(
    id: i64,
    lookup: &HashMap<i64, (i64, String)>,
    memo: &mut HashMap<i64, String>,
    seen: &mut HashSet<i64>,
) -> String {
    if let Some(v) = memo.get(&id) {
        return v.clone();
    }
    let Some(&(parent_id, ref part)) = lookup.get(&id) else {
        memo.insert(id, String::new());
        return String::new();
    };
    if seen.contains(&id) {
        // 环：仅使用自身 path
        let v = part.trim_matches('/').to_string();
        memo.insert(id, v.clone());
        return v;
    }
    if parent_id == 0 || parent_id == id {
        memo.insert(id, part.clone());
        return part.clone();
    }
    if !lookup.contains_key(&parent_id) {
        memo.insert(id, part.clone());
        return part.clone();
    }
    seen.insert(id);
    let parent_full = compute_menu_path(parent_id, lookup, memo, seen);
    seen.remove(&id);
    let full = if parent_full.is_empty() {
        part.clone()
    } else if part.is_empty() {
        parent_full
    } else {
        format!("{parent_full}/{part}")
    };
    memo.insert(id, full.clone());
    full
}

/// ConvertCode：完整 path + 类型 → 权限代码。
fn convert_menu_code(path: &str, title: &str, menu_type: &str) -> Option<String> {
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let segments: Vec<&str> = trimmed.split('/').collect();
    let segments = if segments.len() > 1 {
        &segments[1..]
    } else {
        &segments[..]
    };
    let mut new_paths: Vec<String> = Vec::new();
    for seg in segments {
        let seg = singular_word(seg.trim());
        if seg.is_empty() || seg.starts_with(':') {
            continue;
        }
        new_paths.push(seg);
    }
    let perm_base = new_paths.join(":");
    match menu_type_to_action(title, menu_type) {
        Some(action) => Some(format!("{perm_base}:{action}")),
        None => Some(perm_base),
    }
}

/// typeToAction：菜单类型 → 动作后缀（未知类型无后缀）。
fn menu_type_to_action(title: &str, menu_type: &str) -> Option<String> {
    match menu_type {
        "CATALOG" => Some("dir".to_string()),
        "MENU" => Some("view".to_string()),
        "BUTTON" => Some(button_action(title)),
        "EMBEDDED" => Some("view".to_string()),
        "LINK" => Some("jump".to_string()),
        _ => None,
    }
}

/// buttonAction：按钮标题关键词 → 动作。
fn button_action(title: &str) -> String {
    let title = title.trim();
    if title.is_empty() {
        return "act".to_string();
    }
    let lower = title.to_lowercase();
    const ADD: &[&str] = &[
        "add", "addto", "add+", "create", "new", "plus", "append", "新增", "添加", "创建",
    ];
    const EDIT: &[&str] = &[
        "edit", "update", "modify", "save", "patch", "保存", "修改", "更新", "编辑",
    ];
    const DELETE: &[&str] = &[
        "delete", "del", "remove", "destroy", "drop", "discard", "trash", "删除", "移除", "弃用",
        "清除",
    ];
    const EXPORT: &[&str] = &[
        "export",
        "download",
        "exportcsv",
        "exportexcel",
        "导出",
        "下载",
        "导出为",
    ];
    const IMPORT: &[&str] = &["import", "importcsv", "importexcel", "导入", "导入为"];
    if match_any_keyword(&lower, ADD) {
        return "create".into();
    }
    if match_any_keyword(&lower, EDIT) {
        return "edit".into();
    }
    if match_any_keyword(&lower, DELETE) {
        return "delete".into();
    }
    if match_any_keyword(&lower, IMPORT) {
        return "import".into();
    }
    if match_any_keyword(&lower, EXPORT) {
        return "export".into();
    }
    "act".into()
}

/// matchAnyKeyword：先按 token 精确/前缀匹配，再回退 substring。
fn match_any_keyword(title: &str, keys: &[&str]) -> bool {
    let tokens = tokenize(title);
    for k in keys {
        for tk in &tokens {
            if tk == k || tk.starts_with(k) {
                return true;
            }
        }
    }
    keys.iter().any(|k| title.contains(k))
}

/// tokenize：按非字母数字分段并小写。
fn tokenize(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut buf = String::new();
    for ch in s.chars() {
        if ch.is_alphanumeric() {
            buf.extend(ch.to_lowercase());
        } else if !buf.is_empty() {
            out.push(std::mem::take(&mut buf));
        }
    }
    if !buf.is_empty() {
        out.push(buf);
    }
    out
}

/// MenuPathToModuleName：完整 path 第二段 → 模块名。
fn menu_path_to_module_name(menu_path: &str) -> String {
    let parts: Vec<&str> = menu_path.split('/').collect();
    let mut module = String::new();
    if parts.len() > 1 {
        module = parts[1].trim().to_string();
    }
    if module.is_empty() {
        module = DEFAULT_MODULE.to_string();
    }
    module
}

// ── ApiPermissionConverter ──────────────────────────────────────

/// ConvertCodeByPath：HTTP 方法 + 路径 → resource:action。
fn convert_api_code_by_path(method: &str, path: &str) -> String {
    let resource = api_path_to_resource(path);
    let action = api_method_to_action(method, path);
    format!("{resource}:{action}")
}

fn api_method_to_action(method: &str, path: &str) -> String {
    if path.ends_with("/list") {
        return "view".to_string();
    }
    match method.to_ascii_uppercase().as_str() {
        "GET" => "view".into(),
        "POST" => "create".into(),
        "PUT" | "PATCH" => "edit".into(),
        "DELETE" => "delete".into(),
        _ => method.to_lowercase(),
    }
}

fn api_path_to_resource(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let stripped = strip_version_prefix(path);
    let cleaned = remove_path_params(&stripped);
    if cleaned.is_empty() {
        return String::new();
    }
    let parts: Vec<&str> = cleaned.split('/').collect();
    let mut segs: Vec<String> = Vec::new();
    if let Some(first) = parts.first() {
        let raw = first.trim();
        if raw.is_empty() {
            return String::new();
        }
        let singularized = singularize_segments(raw);
        if let Some(head) = singularized.split(':').next() {
            segs.push(head.to_string());
        }
    }
    segs.join(":")
}

/// ^v[0-9]+(\.[0-9]+)?$（大小写不敏感）
fn is_version_segment(seg: &str) -> bool {
    let rest = match seg.strip_prefix('v').or_else(|| seg.strip_prefix('V')) {
        Some(r) => r,
        None => return false,
    };
    let (major, minor) = match rest.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (rest, None),
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    digits(major) && minor.map(digits).unwrap_or(true)
}

/// stripVersionPrefix：移除路径开头的 /api/ 与 /vN/。
fn strip_version_prefix(p: &str) -> String {
    if p.trim().is_empty() {
        return String::new();
    }
    let trimmed = p.trim_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    let mut parts: Vec<&str> = trimmed.split('/').collect();
    if parts.first().is_some_and(|s| s.eq_ignore_ascii_case("api")) {
        parts.remove(0);
    }
    if let Some(idx) = parts.iter().position(|s| is_version_segment(s)) {
        if idx <= 1 {
            parts.drain(..=idx);
        }
    }
    parts
        .into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("api"))
        .collect::<Vec<_>>()
        .join("/")
}

/// ^\{\s*[^/{}]+\s*}$
fn is_param_segment(seg: &str) -> bool {
    if !(seg.len() >= 2 && seg.starts_with('{') && seg.ends_with('}')) {
        return false;
    }
    let inner = seg[1..seg.len() - 1].trim();
    !inner.is_empty() && !inner.contains(['/', '{', '}'])
}

/// removePathParams：丢弃 {id} 形态的参数段。
fn remove_path_params(p: &str) -> String {
    if p.trim().is_empty() {
        return String::new();
    }
    let trimmed = p.trim_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed
        .split('/')
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_param_segment(s))
        .collect::<Vec<_>>()
        .join("/")
}

/// singularizeSegments：按非字母数字分段，逐段单数化后按原分隔符拼回。
fn singularize_segments(s: &str) -> String {
    if s.trim().is_empty() {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut token = String::new();
    for ch in s.chars() {
        if ch.is_alphanumeric() {
            token.push(ch);
        } else {
            flush_token(&mut token, &mut out);
            out.push(ch);
        }
    }
    flush_token(&mut token, &mut out);
    out
}

fn flush_token(token: &mut String, out: &mut String) {
    if !token.is_empty() {
        out.push_str(&singular_word(token));
        token.clear();
    }
}

// ── stringcase.ToPascalCase ─────────────────────────────────────

/// stringcase.Split：按非字母数字分段后按驼峰边界再拆。
fn split_words(input: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    for token in input.split(|c: char| !c.is_alphanumeric()) {
        if token.is_empty() {
            continue;
        }
        words.extend(split_camel_word(token));
    }
    words
}

/// 驼峰词界读取器（readNumber / readWord 的直译）。
fn split_camel_word(token: &str) -> Vec<String> {
    let chars: Vec<char> = token.chars().collect();
    let is_upper = |c: char| c.is_uppercase();
    let is_digit = |c: char| c.is_ascii_digit();
    let mut out: Vec<String> = Vec::new();
    let mut pos = 0usize;
    while pos < chars.len() {
        let start = pos;
        pos += 1; // readRune
        if is_digit(chars[start]) {
            if pos < chars.len() && is_digit(chars[pos]) {
                while pos < chars.len() && is_digit(chars[pos]) {
                    pos += 1;
                }
            }
        } else if pos < chars.len() && is_upper(chars[pos]) {
            while pos < chars.len() && is_upper(chars[pos]) {
                pos += 1;
            }
            if pos < chars.len() && !is_upper(chars[pos]) && !is_digit(chars[pos]) {
                pos -= 1; // unreadRune
            }
        } else {
            while pos < chars.len() && !is_upper(chars[pos]) && !is_digit(chars[pos]) {
                pos += 1;
            }
        }
        out.push(chars[start..pos].iter().collect());
    }
    out
}

/// stringcase.ToPascalCase。
fn pascal_case(input: &str) -> String {
    let words = split_words(input.trim());
    let mut out = String::new();
    for w in words {
        let mut cs = w.chars();
        if let Some(f) = cs.next() {
            out.extend(f.to_uppercase());
            out.extend(cs.flat_map(|c| c.to_lowercase()));
        }
    }
    out
}

// ── inflection.Singular ─────────────────────────────────────────

#[derive(Clone, Copy, PartialEq)]
enum CaseMode {
    /// 大写变体（UPPER 形式命中，替换字面量同样大写）
    Upper,
    /// 原样
    Exact,
    /// 大小写不敏感
    Fold,
}

fn title_word(s: &str) -> String {
    let mut cs = s.chars();
    match cs.next() {
        Some(f) => f.to_uppercase().collect::<String>() + cs.as_str(),
        None => String::new(),
    }
}

/// 一条常规规则：`[start_anchor] g1 lit [g2(required?)] lit2 [end_anchor]`，
/// 命中段替换为「组1捕获 + repl」。
struct SRule {
    start_anchor: bool,
    g1: &'static [Alt],
    lit: &'static str,
    g2: Option<(&'static [&'static str], bool)>,
    lit2: &'static str,
    end_anchor: bool,
    repl: &'static str,
}

enum Alt {
    Lit(&'static str),
    CharsAny(&'static str), // [..]
    CharsNot(&'static str), // [^..]
}

use Alt::Lit as A;

/// 组/字面量在 pos 处的一次匹配，返回消耗的字节长度。
fn alt_match_len(word: &str, pos: usize, alt: &Alt, mode: CaseMode) -> Option<usize> {
    if !word.is_char_boundary(pos) {
        return None;
    }
    let rest = &word[pos..];
    match alt {
        Alt::Lit(lit) => {
            let hit = match mode {
                CaseMode::Upper => rest.starts_with(&(*lit).to_ascii_uppercase()),
                CaseMode::Exact => rest.starts_with(lit),
                CaseMode::Fold => {
                    rest.is_char_boundary(lit.len()) && rest[..lit.len()].eq_ignore_ascii_case(lit)
                }
            };
            hit.then_some(lit.len())
        }
        Alt::CharsAny(set) => {
            let c = rest.chars().next()?;
            let hit = match mode {
                CaseMode::Upper => (*set).to_ascii_uppercase().contains(c),
                CaseMode::Exact => (*set).contains(c),
                CaseMode::Fold => (*set).contains(c) || (*set).to_ascii_uppercase().contains(c),
            };
            hit.then_some(c.len_utf8())
        }
        Alt::CharsNot(set) => {
            let c = rest.chars().next()?;
            let in_set = match mode {
                CaseMode::Upper => (*set).to_ascii_uppercase().contains(c),
                CaseMode::Exact => (*set).contains(c),
                CaseMode::Fold => (*set).contains(c) || (*set).to_ascii_uppercase().contains(c),
            };
            (!in_set).then_some(c.len_utf8())
        }
    }
}

fn match_lit(word: &str, pos: usize, lit: &str, mode: CaseMode) -> Option<usize> {
    if lit.is_empty() {
        return Some(0);
    }
    if !word.is_char_boundary(pos) {
        return None;
    }
    let rest = &word[pos..];
    let hit = match mode {
        CaseMode::Upper => rest.starts_with(&lit.to_ascii_uppercase()),
        CaseMode::Exact => rest.starts_with(lit),
        CaseMode::Fold => rest.len() >= lit.len() && rest[..lit.len()].eq_ignore_ascii_case(lit),
    };
    hit.then_some(lit.len())
}

fn rule_try(word: &str, mode: CaseMode, r: &SRule) -> Option<String> {
    // 左端优先：从最左起点尝试组1的每个选项（^ 锚定时仅起点 0）
    let scan_to = if r.start_anchor { 0 } else { word.len() };
    let mut start = 0usize;
    while start <= scan_to {
        if !word.is_char_boundary(start) {
            start += 1;
            continue;
        }
        for alt in r.g1 {
            let Some(g1_len) = alt_match_len(word, start, alt, mode) else {
                continue;
            };
            let mut pos = start + g1_len;
            let Some(len) = match_lit(word, pos, r.lit, mode) else {
                continue;
            };
            pos += len;
            if let Some((alts, required)) = r.g2 {
                let mut hit = None;
                for a in alts {
                    if let Some(len) = match_lit(word, pos, a, mode) {
                        hit = Some(len);
                        break;
                    }
                }
                match hit {
                    Some(len) => pos += len,
                    None if required => continue,
                    None => {}
                }
            }
            let Some(len) = match_lit(word, pos, r.lit2, mode) else {
                continue;
            };
            pos += len;
            if r.end_anchor && pos != word.len() {
                continue;
            }
            let g1_text = &word[start..start + g1_len];
            let repl = match mode {
                CaseMode::Upper => r.repl.to_ascii_uppercase(),
                _ => r.repl.to_string(),
            };
            return Some(format!("{}{g1_text}{repl}{}", &word[..start], &word[pos..]));
        }
        start += 1;
    }
    None
}

/// ^(ox)en —— 前缀替换（无尾锚）。
fn rule_oxen(word: &str, mode: CaseMode) -> Option<String> {
    let head = word.get(..4)?;
    let hit = match mode {
        CaseMode::Upper => head == "OXEN",
        CaseMode::Exact => head == "oxen",
        CaseMode::Fold => head.eq_ignore_ascii_case("oxen"),
    };
    if !hit {
        return None;
    }
    Some(format!("{}{}", &word[..2], &word[4..]))
}

/// ^(a)x[ie]s$ —— 整串匹配。
fn rule_axis(word: &str, mode: CaseMode) -> Option<String> {
    let chars: Vec<char> = word.chars().collect();
    if chars.len() != 4 {
        return None;
    }
    let hit = |c: char, set: &str| match mode {
        CaseMode::Upper => (*set).to_ascii_uppercase().contains(c),
        CaseMode::Exact => (*set).contains(c),
        CaseMode::Fold => (*set).contains(c) || (*set).to_ascii_uppercase().contains(c),
    };
    if !hit(chars[0], "a") || !hit(chars[1], "x") || !hit(chars[2], "ie") || !hit(chars[3], "s") {
        return None;
    }
    let repl = match mode {
        CaseMode::Upper => "XIS",
        _ => "xis",
    };
    Some(format!("{}{repl}", chars[0]))
}

/// ([^aeiouy]|qu)ies$ —— 双分支组 + 尾锚。
fn rule_not_vowel_qu_ies(word: &str, mode: CaseMode) -> Option<String> {
    let len = word.len();
    let tail = |lit: &str| match mode {
        CaseMode::Upper => lit.to_ascii_uppercase(),
        _ => lit.to_string(),
    };
    let excluded = match mode {
        CaseMode::Upper => "AEIOUY",
        CaseMode::Exact => "aeiouy",
        CaseMode::Fold => "aeiouyAEIOUY",
    };
    // 5 字符段（g1 = "qu"）起点更靠左，先试
    if len >= 5 {
        if let (Some(g1), Some(t)) = (word.get(len - 5..len - 3), word.get(len - 3..)) {
            let g1_hit = match mode {
                CaseMode::Upper => g1 == "QU",
                CaseMode::Exact => g1 == "qu",
                CaseMode::Fold => g1.eq_ignore_ascii_case("qu"),
            };
            if g1_hit && t == tail("ies") {
                return Some(format!("{}{g1}y", &word[..len - 5]));
            }
        }
    }
    // 4 字符段：g1 = 单个非元音字符
    if len >= 4 {
        if let (Some(g1), Some(t)) = (word.get(len - 4..len - 3), word.get(len - 3..)) {
            if let Some(c) = g1.chars().next() {
                if g1.chars().count() == 1 && !excluded.contains(c) && t == tail("ies") {
                    let repl = match mode {
                        CaseMode::Upper => "Y",
                        _ => "y",
                    };
                    return Some(format!("{}{g1}{repl}", &word[..len - 4]));
                }
            }
        }
    }
    None
}

const BARE: SRule = SRule {
    start_anchor: false,
    g1: &[],
    lit: "",
    g2: None,
    lit2: "",
    end_anchor: true,
    repl: "",
};
use crate::data::{
    api_repo, menu_repo, permission_api_repo, permission_group_repo, permission_menu_repo,
    permission_repo,
};

/// 编译序的常规规则（声明倒序 × Upper/Exact/Fold）。
fn regular_rules() -> Vec<(&'static str, SRule)> {
    vec![
        (
            "db",
            SRule {
                g1: &[A("database")],
                lit: "s",
                repl: "",
                ..BARE
            },
        ),
        (
            "quiz",
            SRule {
                g1: &[A("quiz")],
                lit: "zes",
                repl: "",
                ..BARE
            },
        ),
        (
            "matr",
            SRule {
                g1: &[A("matr")],
                lit: "ices",
                repl: "ix",
                ..BARE
            },
        ),
        (
            "vertind",
            SRule {
                g1: &[A("vert"), A("ind")],
                lit: "ices",
                repl: "ex",
                ..BARE
            },
        ),
        (
            "alias",
            SRule {
                g1: &[A("alias"), A("status")],
                g2: Some((&["es"], false)),
                repl: "",
                ..BARE
            },
        ),
        (
            "octop",
            SRule {
                g1: &[A("octop"), A("vir")],
                g2: Some((&["us", "i"], true)),
                repl: "us",
                ..BARE
            },
        ),
        (
            "cristest",
            SRule {
                g1: &[A("cris"), A("test")],
                g2: Some((&["is", "es"], true)),
                repl: "is",
                ..BARE
            },
        ),
        (
            "shoe",
            SRule {
                g1: &[A("shoe")],
                lit: "s",
                repl: "",
                ..BARE
            },
        ),
        (
            "oes",
            SRule {
                g1: &[A("o")],
                lit: "es",
                repl: "",
                ..BARE
            },
        ),
        (
            "bus",
            SRule {
                g1: &[A("bus")],
                g2: Some((&["es"], false)),
                repl: "",
                ..BARE
            },
        ),
        (
            "mlouse",
            SRule {
                start_anchor: true,
                g1: &[A("m"), A("l")],
                lit: "ice",
                repl: "ouse",
                ..BARE
            },
        ),
        (
            "xchsssh",
            SRule {
                g1: &[A("x"), A("ch"), A("ss"), A("sh")],
                lit: "es",
                repl: "",
                ..BARE
            },
        ),
        (
            "cookies",
            SRule {
                g1: &[A("c")],
                lit: "ookies",
                repl: "ookie",
                ..BARE
            },
        ),
        (
            "movies",
            SRule {
                g1: &[A("m")],
                lit: "ovies",
                repl: "ovie",
                ..BARE
            },
        ),
        (
            "series",
            SRule {
                g1: &[A("s")],
                lit: "eries",
                repl: "eries",
                ..BARE
            },
        ),
        (
            "lrves",
            SRule {
                g1: &[A("l"), A("r")],
                lit: "ves",
                repl: "f",
                ..BARE
            },
        ),
        (
            "tive",
            SRule {
                g1: &[A("tive")],
                lit: "s",
                repl: "",
                ..BARE
            },
        ),
        (
            "hive",
            SRule {
                g1: &[A("hive")],
                lit: "s",
                repl: "",
                ..BARE
            },
        ),
        (
            "notfves",
            SRule {
                g1: &[Alt::CharsNot("f")],
                lit: "ves",
                repl: "fe",
                ..BARE
            },
        ),
        (
            "analy",
            SRule {
                start_anchor: true,
                g1: &[A("analy")],
                g2: Some((&["sis", "ses"], true)),
                repl: "sis",
                ..BARE
            },
        ),
        (
            "analygroup",
            SRule {
                g1: &[
                    A("analy"),
                    A("ba"),
                    A("diagno"),
                    A("parenthe"),
                    A("progno"),
                    A("synop"),
                    A("the"),
                ],
                g2: Some((&["sis", "ses"], true)),
                repl: "sis",
                ..BARE
            },
        ),
        (
            "tia",
            SRule {
                g1: &[Alt::CharsAny("ti")],
                lit: "a",
                repl: "um",
                ..BARE
            },
        ),
        (
            "news",
            SRule {
                g1: &[A("n")],
                lit: "ews",
                repl: "ews",
                ..BARE
            },
        ),
        (
            "ss",
            SRule {
                g1: &[A("ss")],
                repl: "",
                ..BARE
            },
        ),
        (
            "s",
            SRule {
                g1: &[A("")],
                lit: "s",
                repl: "",
                ..BARE
            },
        ),
    ]
}

/// inflection.Singular：uncountable → irregular → 常规规则表
/// （Upper/Exact/Fold 三变体依次尝试，首个命中即返回）。
fn singular_word(word: &str) -> String {
    const UNCOUNTABLE: &[&str] = &[
        "equipment",
        "information",
        "rice",
        "money",
        "species",
        "series",
        "fish",
        "sheep",
        "jeans",
        "police",
    ];
    if UNCOUNTABLE.iter().any(|u| word.eq_ignore_ascii_case(u)) {
        return word.to_string();
    }

    const IRREGULAR: &[(&str, &str)] = &[
        ("person", "people"),
        ("man", "men"),
        ("child", "children"),
        ("sex", "sexes"),
        ("move", "moves"),
        ("mombie", "mombies"),
    ];
    for (sing, plur) in IRREGULAR {
        let variants = [
            ((*plur).to_ascii_uppercase(), (*sing).to_ascii_uppercase()),
            (title_word(plur), title_word(sing)),
            ((*plur).to_string(), (*sing).to_string()),
        ];
        for (p, s) in variants {
            if let Some(rest) = word.strip_suffix(p.as_str()) {
                return format!("{rest}{s}");
            }
        }
    }

    for (name, rule) in regular_rules() {
        for mode in [CaseMode::Upper, CaseMode::Exact, CaseMode::Fold] {
            if let Some(out) = rule_try(word, mode, &rule) {
                return out;
            }
        }
        // 三个特例规则穿插在编译序里
        match name {
            "vertind" => {
                // ^(ox)en 在 (vert|ind)ices 与 (alias|status) 之间
                for mode in [CaseMode::Upper, CaseMode::Exact, CaseMode::Fold] {
                    if let Some(out) = rule_oxen(word, mode) {
                        return out;
                    }
                }
            }
            "octop" => {
                // ^(a)x[ie]s$ 在 (octop|vir) 与 (cris|test) 之间
                for mode in [CaseMode::Upper, CaseMode::Exact, CaseMode::Fold] {
                    if let Some(out) = rule_axis(word, mode) {
                        return out;
                    }
                }
            }
            "series" => {
                // ([^aeiouy]|qu)ies$ 在 (s)eries 与 ([lr])ves 之间
                for mode in [CaseMode::Upper, CaseMode::Exact, CaseMode::Fold] {
                    if let Some(out) = rule_not_vowel_qu_ies(word, mode) {
                        return out;
                    }
                }
            }
            _ => {}
        }
    }

    word.to_string()
}

// The converter tests live inside `mod sync` so the private pure
// helpers stay private — the module is this file's tail.
#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal menu row carrying only the path-composition fields.
    fn menu(id: i64, parent_id: i64, path: &str) -> sys_menus::Model {
        sys_menus::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            remark: None,
            status: "ON".to_string(),
            tenant_id: Some(0),
            r#type: Some("MENU".to_string()),
            path: Some(path.to_string()),
            redirect: None,
            alias: None,
            name: None,
            component: None,
            meta: None,
            parent_id: Some(parent_id),
        }
    }

    fn paths_of(menus: &[sys_menus::Model]) -> Vec<String> {
        menus
            .iter()
            .map(|m| m.path.clone().unwrap_or_default())
            .collect()
    }

    // ── ComposeMenuPaths ────────────────────────────────────────

    #[test]
    fn compose_menu_paths_joins_the_ancestor_chain() {
        let mut menus = vec![menu(1, 0, "admin"), menu(2, 1, "users"), menu(3, 2, "list")];
        compose_menu_paths(&mut menus);
        assert_eq!(
            paths_of(&menus),
            vec!["admin", "admin/users", "admin/users/list"]
        );
    }

    #[test]
    fn compose_menu_paths_keeps_root_part_verbatim() {
        let mut menus = vec![menu(1, 0, "/admin/")];
        compose_menu_paths(&mut menus);
        assert_eq!(paths_of(&menus), vec!["/admin/"]);
    }

    #[test]
    fn compose_menu_paths_falls_back_to_own_part_without_parent() {
        let mut menus = vec![menu(7, 99, "orphan")];
        compose_menu_paths(&mut menus);
        assert_eq!(paths_of(&menus), vec!["orphan"]);

        // Self-parent counts as a root.
        let mut menus = vec![menu(5, 5, "solo")];
        compose_menu_paths(&mut menus);
        assert_eq!(paths_of(&menus), vec!["solo"]);
    }

    #[test]
    fn compose_menu_paths_skips_empty_parts() {
        // Parent's empty path contributes nothing.
        let mut menus = vec![menu(1, 0, ""), menu(2, 1, "child")];
        compose_menu_paths(&mut menus);
        assert_eq!(paths_of(&menus), vec!["", "child"]);

        // A child's empty part inherits the parent path whole.
        let mut menus = vec![menu(1, 0, "p"), menu(2, 1, "")];
        compose_menu_paths(&mut menus);
        assert_eq!(paths_of(&menus), vec!["p", "p"]);
    }

    #[test]
    fn compose_menu_paths_breaks_cycles_on_the_seen_set() {
        // 1 → 2 → 1: the cycle detection returns the own part for
        // the re-entered node, so id 1 composes onto it once more.
        let mut menus = vec![menu(1, 2, "a"), menu(2, 1, "b")];
        compose_menu_paths(&mut menus);
        assert_eq!(paths_of(&menus), vec!["a/b/a", "a/b"]);
    }

    // ── ConvertCode ─────────────────────────────────────────────
    // Mirrors TestMenuPermissionConverter_ConvertCode
    // (go-wind-cms pkg/utils/converter/menu_test.go).

    #[test]
    fn convert_menu_code_matches_reference_table() {
        let table = [
            ("catalog dir", "/users", "", "CATALOG", "user:dir"),
            ("menu view", "/orders/", "", "MENU", "order:view"),
            ("embedded view", "/foo", "", "EMBEDDED", "foo:view"),
            ("link jump", "/admin/settings", "", "LINK", "setting:jump"),
            (
                "button default act",
                "admin/button",
                "",
                "BUTTON",
                "button:act",
            ),
            (
                "button create (中文)",
                "/users",
                "新增",
                "BUTTON",
                "user:create",
            ),
            (
                "button export (中文)",
                "/reports",
                "导出",
                "BUTTON",
                "report:export",
            ),
            ("complex keep", "/admin/inner", "", "MENU", "inner:view"),
        ];
        for (name, path, title, typ, want) in table {
            assert_eq!(
                convert_menu_code(path, title, typ).as_deref(),
                Some(want),
                "{name}"
            );
        }
    }

    #[test]
    fn convert_menu_code_blank_path_yields_none() {
        assert_eq!(convert_menu_code("", "", "MENU"), None);
        assert_eq!(convert_menu_code("   ", "", "MENU"), None);
        assert_eq!(convert_menu_code("/", "", "MENU"), None);
        assert_eq!(convert_menu_code("//", "", "MENU"), None);
    }

    #[test]
    fn convert_menu_code_drops_first_segment_and_param_segments() {
        // The head module segment never enters the code; `:id`
        // param segments are skipped (empty base + action suffix,
        // same as the reference).
        assert_eq!(
            convert_menu_code("/users/:id", "", "MENU").as_deref(),
            Some(":view")
        );
        assert_eq!(
            convert_menu_code("/opa/users/:id", "", "MENU").as_deref(),
            Some("user:view")
        );
    }

    // ── typeToAction / buttonAction ─────────────────────────────
    // Mirrors TestMenuPermissionConverter_typeToAction.

    #[test]
    fn menu_type_to_action_matches_reference_table() {
        let table = [
            ("catalog -> dir", "", "CATALOG", Some("dir")),
            ("menu -> access", "", "MENU", Some("view")),
            ("embedded -> view", "", "EMBEDDED", Some("view")),
            ("link -> jump", "", "LINK", Some("jump")),
            ("unknown type -> empty", "", "TYPE(999)", None),
        ];
        for (name, title, typ, want) in table {
            assert_eq!(menu_type_to_action(title, typ).as_deref(), want, "{name}");
        }
    }

    #[test]
    fn button_action_matches_reference_table() {
        let table = [
            ("button empty -> act", "", "act"),
            ("button trim space -> act", "   ", "act"),
            ("button add Chinese -> create", "新增", "create"),
            ("button add English -> create", "Add User", "create"),
            ("button edit -> edit", "编辑", "edit"),
            ("button save -> edit", "Save", "edit"),
            ("button delete -> delete", "删除", "delete"),
            ("button import -> import", "导入", "import"),
            ("button export -> export", "导出", "export"),
            (
                "button mixed -> create (prefix match)",
                "Add-to-list",
                "create",
            ),
            (
                "button substring fallback -> export",
                "一键导出为Excel",
                "export",
            ),
        ];
        for (name, title, want) in table {
            assert_eq!(button_action(title), want, "{name}");
        }
    }

    // ── MenuPathToModuleName ────────────────────────────────────

    #[test]
    fn menu_path_to_module_name_takes_the_second_segment() {
        assert_eq!(menu_path_to_module_name("/admin/v1/users"), "admin");
        assert_eq!(menu_path_to_module_name("/users"), "users");
        assert_eq!(menu_path_to_module_name("/admin/"), "admin");
    }

    #[test]
    fn menu_path_to_module_name_falls_back_to_default_module() {
        // No second segment — the DefaultBizPermissionModule.
        assert_eq!(menu_path_to_module_name("users"), DEFAULT_MODULE);
        assert_eq!(menu_path_to_module_name(""), DEFAULT_MODULE);
        assert_eq!(menu_path_to_module_name("/"), DEFAULT_MODULE);
        assert_eq!(menu_path_to_module_name("//x"), DEFAULT_MODULE);
    }

    // ── ConvertCodeByPath ───────────────────────────────────────
    // Mirrors TestApiPermissionConverter_ConvertByPath
    // (go-wind-cms pkg/utils/converter/api_test.go).

    #[test]
    fn convert_api_code_by_path_matches_reference_table() {
        let cases = [
            ("get list users", "GET", "/v1/users", "user:view"),
            ("get single user", "GET", "/v1/users/{id}", "user:view"),
            ("create user", "POST", "/v1/users", "user:create"),
            ("update user", "PUT", "/v1/users/{id}", "user:edit"),
            ("delete user", "DELETE", "/v1/users/{id}", "user:delete"),
            (
                "nested admin settings",
                "GET",
                "/api/v1/admin/settings",
                "admin:view",
            ),
            ("hyphen group", "GET", "/v1/user-groups", "user-group:view"),
            (
                "get task by typeNames",
                "GET",
                "/admin/v1/tasks:type-names",
                "task:view",
            ),
            ("walk route", "GET", "/admin/v1/apis/walk-route", "api:view"),
        ];
        for (name, method, path, want) in cases {
            assert_eq!(convert_api_code_by_path(method, path), want, "{name}");
        }
    }

    // ── methodToAction ──────────────────────────────────────────

    #[test]
    fn api_method_to_action_matches_reference_table() {
        let cases = [
            ("GET -> view", "GET", "/v1/users", "view"),
            ("get lowercase -> view", "get", "/v1/users", "view"),
            ("POST -> create", "POST", "/v1/users", "create"),
            ("mixed case POST -> create", "PoSt", "/v1/users", "create"),
            ("PUT -> edit", "PUT", "/v1/users/1", "edit"),
            ("PATCH -> edit", "PATCH", "/v1/users/1", "edit"),
            ("DELETE -> delete", "DELETE", "/v1/users/1", "delete"),
            (
                "unknown method -> lowercase",
                "OPTIONS",
                "/v1/users",
                "options",
            ),
            (
                "path ends with /list overrides method",
                "POST",
                "/v1/users/list",
                "view",
            ),
            (
                "path ends with /list and GET",
                "GET",
                "/v1/users/list",
                "view",
            ),
        ];
        for (name, method, path, want) in cases {
            assert_eq!(api_method_to_action(method, path), want, "{name}");
        }
    }

    // ── stripVersionPrefix ──────────────────────────────────────

    #[test]
    fn strip_version_prefix_matches_reference_table() {
        let cases = [
            ("empty", "", ""),
            ("root slash", "/", ""),
            ("no leading slash v1/users", "v1/users", "users"),
            ("v1 users", "/v1/users", "users"),
            ("api v1 admin", "/api/v1/admin/settings", "admin/settings"),
            ("v2 only", "/v2", ""),
            ("v10 without slash", "v10", ""),
            ("api v10", "/api/v10", ""),
            ("double slash after version", "/api/v1//admin", "admin"),
            ("minor version after version", "/api/v1.9/admin", "admin"),
            ("no version path", "/foo/bar", "foo/bar"),
            (
                "version mid path stays",
                "/admin/v1/tasks:type-names",
                "tasks:type-names",
            ),
        ];
        for (name, input, want) in cases {
            assert_eq!(strip_version_prefix(input), want, "{name}");
        }
    }

    #[test]
    fn is_version_segment_is_version_shaped() {
        assert!(is_version_segment("v1"));
        assert!(is_version_segment("V10"));
        assert!(is_version_segment("v1.9"));
        assert!(!is_version_segment("videos"));
        assert!(!is_version_segment("v"));
        assert!(!is_version_segment("v1.x"));
        assert!(!is_version_segment("1"));
    }

    // ── removePathParams ────────────────────────────────────────

    #[test]
    fn remove_path_params_matches_reference_table() {
        let cases = [
            ("empty", "", ""),
            ("root slash", "/", ""),
            ("only param", "/{id}", ""),
            ("only param no slash", "{id}", ""),
            ("param with spaces", "/{ id }/", ""),
            ("simple resource", "/users", "users"),
            ("resource with param", "/users/{id}", "users"),
            (
                "nested resources",
                "/users/{id}/posts/{postId}",
                "users/posts",
            ),
            ("trailing slash", "/users/{id}/posts/", "users/posts"),
            ("leading param", "/{id}/users", "users"),
            ("all params", "/{id}/{pid}", ""),
            ("double slashes", "/users//{id}//posts", "users/posts"),
            (
                "colon segment",
                "/tasks:type-names/{id}",
                "tasks:type-names",
            ),
        ];
        for (name, input, want) in cases {
            assert_eq!(remove_path_params(input), want, "{name}");
        }
    }

    #[test]
    fn is_param_segment_is_braced_shape() {
        assert!(is_param_segment("{id}"));
        assert!(is_param_segment("{ postId }"));
        assert!(!is_param_segment("{}"));
        assert!(!is_param_segment("{ }"));
        assert!(!is_param_segment("{a/b}"));
        assert!(!is_param_segment("{a}b"));
        assert!(!is_param_segment("id"));
    }

    // ── singularizeSegments ─────────────────────────────────────

    #[test]
    fn singularize_segments_matches_reference_table() {
        let cases = [
            ("empty", "", ""),
            ("already singular", "user:profile", "user:profile"),
            ("simple plural", "tasks", "task"),
            ("colon segments", "tasks:type-names", "task:type-name"),
            ("hyphen segments", "tasks-users", "task-user"),
            ("underline segments", "tasks_users", "task_user"),
            ("slash and underscore", "tasks/type_names", "task/type_name"),
            (
                "mixed separators",
                "tasks::names--items",
                "task::name--item",
            ),
            ("irregular plural", "statuses:passes", "status:pass"),
            (
                "multiple separators preserved",
                "tasks--and__more::names",
                "task--and__more::name",
            ),
        ];
        for (name, input, want) in cases {
            assert_eq!(singularize_segments(input), want, "{name}");
        }
    }

    // ── inflection.Singular ─────────────────────────────────────

    #[test]
    fn singular_word_handles_the_regular_table() {
        let cases = [
            ("users", "user"),
            ("orders", "order"),
            ("settings", "setting"),
            ("tasks", "task"),
            ("groups", "group"),
            ("statuses", "status"),
            ("alias", "alias"),
            ("passes", "pass"),
            ("movies", "movie"),
            ("cookies", "cookie"),
            ("wives", "wife"),
            ("lives", "life"),
            ("analyses", "analysis"),
            ("matrices", "matrix"),
            ("vertices", "vertex"),
            ("indices", "index"),
            ("quizzes", "quiz"),
            ("bacteria", "bacterium"),
            ("data", "datum"),
            ("oxen", "ox"),
            ("axes", "axis"),
            ("databases", "database"),
            // Already singular passes through.
            ("user", "user"),
            ("profile", "profile"),
            ("", ""),
        ];
        for (word, want) in cases {
            assert_eq!(singular_word(word), want, "{word}");
        }
    }

    #[test]
    fn singular_word_irregulars_map_by_suffix() {
        let cases = [
            ("people", "person"),
            ("children", "child"),
            ("men", "man"),
            ("sexes", "sex"),
            ("moves", "move"),
            ("mombies", "mombie"),
            // The title-case variant is tried before the exact one.
            ("Men", "Man"),
            ("People", "Person"),
        ];
        for (word, want) in cases {
            assert_eq!(singular_word(word), want, "{word}");
        }
    }

    #[test]
    fn singular_word_uncountables_pass_through() {
        for word in [
            "equipment",
            "information",
            "rice",
            "money",
            "species",
            "series",
            "fish",
            "sheep",
            "jeans",
            "police",
        ] {
            assert_eq!(singular_word(word), word, "{word}");
        }
    }

    #[test]
    fn singular_word_tries_upper_then_exact_case() {
        assert_eq!(singular_word("USERS"), "USER");
        assert_eq!(singular_word("Users"), "User");
        assert_eq!(singular_word("STATUSES"), "STATUS");
    }

    // ── stringcase.ToPascalCase ─────────────────────────────────

    #[test]
    fn split_words_splits_on_non_alphanumerics() {
        assert_eq!(split_words("hello_world"), vec!["hello", "world"]);
        assert_eq!(split_words("task_view"), vec!["task", "view"]);
        assert_eq!(split_words(""), Vec::<String>::new());
        assert_eq!(split_words("__"), Vec::<String>::new());
    }

    #[test]
    fn split_camel_word_walks_case_and_digit_boundaries() {
        assert_eq!(split_camel_word("adminAPI"), vec!["admin", "API"]);
        assert_eq!(split_camel_word("HTTPServer"), vec!["HTTP", "Server"]);
        assert_eq!(split_camel_word("user"), vec!["user"]);
        assert_eq!(split_camel_word("v2"), vec!["v", "2"]);
    }

    #[test]
    fn pascal_case_titles_each_word() {
        // The sync face derives api-derived permission names this
        // way: code ':' → '_' → PascalCase.
        assert_eq!(pascal_case(&"task:view".replace(':', "_")), "TaskView");
        assert_eq!(pascal_case("hello_world"), "HelloWorld");
        assert_eq!(pascal_case("user"), "User");
        assert_eq!(pascal_case("HTTPServer"), "HttpServer");
        assert_eq!(pascal_case("admin_api"), "AdminApi");
        assert_eq!(pascal_case(""), "");
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::state::AppState;
    use crate::test_support::{db_err, exec_n, sql_log, state_over};
    use sea_orm::{DatabaseBackend, IntoMockRow, MockDatabase, MockRow};
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use store::entities::sys_apis;

    // ── the scripted database ────────────────────────────────────────

    /// One scripted statement of the sync pipeline: the rows a SELECT
    /// (or a RETURNING write) answers, a write without RETURNING
    /// succeeding, or a failing read / write.
    enum Step {
        Rows(Vec<MockRow>),
        Exec,
        QErr,
        EErr,
    }

    /// A state over the scripted statements. The mock keeps two
    /// independent queues (reads, writes) consumed in execution order,
    /// so each `Step` lands on the next statement of its kind.
    fn state_of(steps: Vec<Step>) -> Arc<AppState> {
        let mock =
            steps
                .into_iter()
                .fold(
                    MockDatabase::new(DatabaseBackend::Postgres),
                    |db, step| match step {
                        Step::Rows(rows) => db.append_query_results([rows]),
                        Step::QErr => db.append_query_errors([db_err()]),
                        Step::Exec => db.append_exec_results([exec_n(1)]),
                        Step::EErr => db.append_exec_errors([db_err()]),
                    },
                );
        state_over(mock.into_connection())
    }

    /// Every statement executed so far, drained from the mock's log in
    /// execution order: its SQL and its bound values.
    fn statements(db: &DatabaseConnection) -> Vec<(String, Vec<sea_orm::Value>)> {
        db.clone()
            .into_transaction_log()
            .iter()
            .flat_map(|t| t.statements())
            .map(|s| {
                (
                    s.sql.clone(),
                    s.values
                        .as_ref()
                        .map(|v| v.iter().cloned().collect())
                        .unwrap_or_default(),
                )
            })
            .collect()
    }

    /// The string values a statement bound.
    fn strings_of(values: &[sea_orm::Value]) -> Vec<String> {
        values
            .iter()
            .filter_map(|v| match v {
                sea_orm::Value::String(Some(s)) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    /// The integer values a statement bound.
    fn ints_of(values: &[sea_orm::Value]) -> Vec<i64> {
        values
            .iter()
            .filter_map(|v| match v {
                sea_orm::Value::BigInt(Some(n)) => Some(*n),
                _ => None,
            })
            .collect()
    }

    // ── the row fixtures ─────────────────────────────────────────────

    /// An entity row as the mock answers it.
    fn row<M: sea_orm::ModelTrait>(model: M) -> MockRow {
        model.into_mock_row()
    }

    /// A menu row carrying the derivation fields.
    fn menu(
        id: i64,
        parent_id: i64,
        path: Option<&str>,
        typ: Option<&str>,
        name: Option<&str>,
    ) -> sys_menus::Model {
        sys_menus::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            remark: None,
            status: "ON".to_string(),
            tenant_id: Some(0),
            r#type: typ.map(str::to_string),
            path: path.map(str::to_string),
            redirect: None,
            alias: None,
            name: name.map(str::to_string),
            component: None,
            meta: None,
            parent_id: Some(parent_id),
        }
    }

    /// An enabled api row registered under its own operation id.
    fn api(id: i64, module: &str, method: &str, path: &str) -> sys_apis::Model {
        sys_apis::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            status: "ON".to_string(),
            tenant_id: Some(0),
            description: None,
            module: Some(module.to_string()),
            module_description: None,
            operation: Some(format!("op{id}")),
            path: Some(path.to_string()),
            method: Some(method.to_string()),
            scope: None,
        }
    }

    fn group(id: i64, name: &str, module: &str) -> sys_permission_groups::Model {
        sys_permission_groups::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            description: None,
            status: "ON".to_string(),
            sort_order: Some(1),
            path: None,
            tenant_id: None,
            name: name.to_string(),
            module: Some(module.to_string()),
            parent_id: None,
        }
    }

    /// A stored biz permission row.
    fn perm(id: i64, code: &str) -> sys_permissions::Model {
        sys_permissions::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            status: "ON".to_string(),
            description: None,
            tenant_id: Some(0),
            name: code.to_string(),
            code: code.to_string(),
            group_id: None,
        }
    }

    /// The RETURNING answer of one derived-binding insert: the new
    /// row's id.
    fn binding() -> MockRow {
        BTreeMap::from([("id".to_string(), sea_orm::Value::BigInt(Some(1)))]).into_mock_row()
    }

    fn perm_draft(code: &str) -> PermDraft {
        PermDraft {
            name: code.to_string(),
            code: code.to_string(),
            menu_ids: vec![1],
            api_ids: Vec::new(),
            group_id: Some(3),
        }
    }

    // ── the sync scripts ─────────────────────────────────────────────

    /// The statement script of the full MERGE over a catalog `System`
    /// with two menus (`User`, `Role`) and four registered apis, against
    /// a store already holding the two view codes plus one stale code:
    /// the two scans, the group truncate + rebuild, the baseline, the
    /// update leg (per existing code: the in-place update, then the api
    /// and the menu bindings replaced), the bulk insert, the insert leg's
    /// bindings, and the cascade delete of the stale code.
    fn merge_steps() -> Vec<Step> {
        let rows = |ms: Vec<MockRow>| Step::Rows(ms);
        vec![
            rows(vec![
                row(menu(3, 0, Some("/system"), Some("CATALOG"), Some("System"))),
                row(menu(2, 3, Some("user"), Some("MENU"), Some("User"))),
                row(menu(1, 3, Some("role"), Some("MENU"), Some("Role"))),
            ]), // 0: the enabled menus
            rows(vec![
                row(api(11, "m", "GET", "/v1/users")),
                row(api(12, "m", "POST", "/v1/users")),
                row(api(13, "m", "GET", "/v1/roles")),
                row(api(14, "m", "GET", "/v1/other-things")),
            ]), // 1: the enabled apis
            Step::Exec, // 2: TruncateBizGroup
            rows(vec![
                row(group(100, "未分类", "uncategorized")),
                row(group(101, "System", "system")),
            ]), // 3: the rebuilt groups (RETURNING)
            rows(vec![
                row(perm(50, "role:view")),
                row(perm(51, "user:view")),
                row(perm(99, "legacy:thing")),
            ]), // 4: the MERGE baseline
            rows(vec![row(perm(51, "user:view"))]), // 5: UpdateForSync user:view
            Step::Exec, // 6: its api bindings cleared
            rows(vec![binding()]), // 7: api 11 bound
            Step::Exec, // 8: its menu bindings cleared
            rows(vec![binding()]), // 9: menu 2 bound
            rows(vec![row(perm(50, "role:view"))]), // 10: UpdateForSync role:view
            Step::Exec, // 11
            rows(vec![binding()]), // 12: api 13 bound
            Step::Exec, // 13
            rows(vec![binding()]), // 14: menu 1 bound
            rows(vec![
                row(perm(200, "system:dir")),
                row(perm(201, "user:create")),
                row(perm(202, "other-thing:view")),
            ]), // 15: the insert leg (RETURNING)
            rows(vec![binding()]), // 16: system:dir ← menu 3
            rows(vec![binding()]), // 17: user:create ← api 12
            rows(vec![binding()]), // 18: other-thing:view ← api 14
            Step::Exec, // 19: DeleteByIDs: the permission rows
            Step::Exec, // 20: …their api bindings
            Step::Exec, // 21: …their menu bindings
            Step::Exec, // 22: …their role grants
        ]
    }

    /// The statement script of a derivation over the menu shapes: two
    /// catalogs (one under a leading slash, one without — the default
    /// module) each with a child, a BUTTON, an unknown type, a path-less
    /// menu, and one registered api, against an empty store.
    fn shape_steps() -> Vec<Step> {
        vec![
            Step::Rows(vec![
                row(menu(11, 10, Some("jobs"), Some("MENU"), Some("Jobs"))),
                row(menu(10, 0, Some("tools"), Some("CATALOG"), Some("Tools"))),
                row(menu(9, 8, Some("profile"), Some("MENU"), Some("Profile"))),
                row(menu(
                    8,
                    0,
                    Some("/settings"),
                    Some("CATALOG"),
                    Some("Settings"),
                )),
                row(menu(7, 0, Some("/users"), Some("EXT"), Some("Users"))),
                row(menu(6, 0, Some("/users"), Some("BUTTON"), Some("新增"))),
                row(menu(5, 0, None, None, None)),
            ]), // 0
            Step::Rows(vec![row(api(11, "m", "GET", "/v1/users"))]), // 1
            Step::Exec,                                              // 2
            Step::Rows(vec![
                row(group(100, "未分类", "uncategorized")),
                row(group(101, "Tools", "biz")),
                row(group(102, "Settings", "settings")),
            ]), // 3
            Step::Rows(vec![]),                                      // 4: nothing stored yet
            Step::Rows(vec![
                row(perm(200, "tool:dir")),
                row(perm(201, "setting:dir")),
                row(perm(202, "user")),
                row(perm(203, "user:create")),
                row(perm(204, "profile:view")),
                row(perm(205, "job:view")),
                row(perm(206, "user:view")),
            ]), // 5: every derived code inserts
            Step::Rows(vec![binding()]),                             // 6: tool:dir ← menu 10
            Step::Rows(vec![binding()]),                             // 7: setting:dir ← menu 8
            Step::Rows(vec![binding()]),                             // 8: user ← menu 7
            Step::Rows(vec![binding()]),                             // 9: user:create ← menu 6
            Step::Rows(vec![binding()]),                             // 10: profile:view ← menu 9
            Step::Rows(vec![binding()]),                             // 11: job:view ← menu 11
            Step::Rows(vec![binding()]),                             // 12: user:view ← api 11
        ]
    }

    // ── map_entry ────────────────────────────────────────────────────

    #[test]
    fn map_entry_appends_new_modules_and_returns_theirs_in_insertion_order() {
        let mut map: Vec<(String, Vec<usize>)> = Vec::new();
        map_entry(&mut map, "b").push(1);
        map_entry(&mut map, "a").push(2);
        // A known module hands back its own index list.
        map_entry(&mut map, "b").push(3);
        map_entry(&mut map, "b").extend([4, 5]);
        assert_eq!(
            map,
            [
                ("b".to_string(), vec![1, 3, 4, 5]),
                ("a".to_string(), vec![2]),
            ]
        );
    }

    // ── append_apis ──────────────────────────────────────────────────

    #[tokio::test]
    async fn append_apis_folds_the_registry_into_codes_modules_and_names() {
        let mut perms = vec![perm_draft("user:view"), perm_draft("role:view")];
        let mut map = vec![
            ("sys".to_string(), vec![0usize]),
            ("sys2".to_string(), vec![1usize]),
        ];
        let state = state_of(vec![Step::Rows(vec![
            row(api(11, "a", "GET", "/v1/users")),
            // The same code again folds onto the first api.
            row(api(15, "a", "GET", "/v1/users")),
            row(api(12, "b", "POST", "/v1/roles")),
            row(api(14, "c", "GET", "/v1/things")),
        ])]);
        append_apis(&state.db, &mut perms, &mut map).await.unwrap();
        // The scan order is module, then path and operation descending:
        // op15 lands before op11 on the existing view code.
        assert_eq!(perms[0].api_ids, [15, 11]);
        assert!(perms[1].api_ids.is_empty());
        // The remaining codes become perms named after their code, hung
        // on the module whose perms share their prefix — else the
        // uncategorized module.
        assert_eq!(
            (perms[2].code.as_str(), perms[2].name.as_str()),
            ("role:create", "RoleCreate")
        );
        assert_eq!(perms[2].api_ids, [12]);
        assert!(perms[2].menu_ids.is_empty());
        assert_eq!(perms[2].group_id, None);
        assert_eq!(
            (perms[3].code.as_str(), perms[3].name.as_str()),
            ("thing:view", "ThingView")
        );
        assert_eq!(perms[3].api_ids, [14]);
        assert_eq!(
            map,
            [
                ("sys".to_string(), vec![0]),
                ("sys2".to_string(), vec![1, 2]),
                ("uncategorized".to_string(), vec![3]),
            ]
        );
        // An empty registry leaves the drafts alone; a failing scan
        // answers Internal.
        let state = state_of(vec![Step::Rows(vec![])]);
        append_apis(&state.db, &mut perms, &mut map).await.unwrap();
        assert_eq!((perms.len(), map.len()), (4, 3));
        let state = state_of(vec![Step::QErr]);
        let err = append_apis(&state.db, &mut perms, &mut map)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── sync_permissions ─────────────────────────────────────────────

    #[tokio::test]
    async fn sync_runs_the_full_merge_pipeline_in_order() {
        let state = state_of(merge_steps());
        sync_permissions(&state.db, Some(7)).await.unwrap();
        let stmts = statements(&state.db);
        let log: Vec<&str> = stmts.iter().map(|(sql, _)| sql.as_str()).collect();
        let shape = [
            r#"FROM "sys_menus""#,
            r#"FROM "sys_apis""#,
            r#"DELETE FROM "sys_permission_groups""#,
            r#"INSERT INTO "sys_permission_groups""#,
            r#"FROM "sys_permissions""#,
            r#"UPDATE "sys_permissions""#,
            r#"DELETE FROM "sys_permission_apis""#,
            r#"INSERT INTO "sys_permission_apis""#,
            r#"DELETE FROM "sys_permission_menus""#,
            r#"INSERT INTO "sys_permission_menus""#,
            r#"UPDATE "sys_permissions""#,
            r#"DELETE FROM "sys_permission_apis""#,
            r#"INSERT INTO "sys_permission_apis""#,
            r#"DELETE FROM "sys_permission_menus""#,
            r#"INSERT INTO "sys_permission_menus""#,
            r#"INSERT INTO "sys_permissions""#,
            r#"INSERT INTO "sys_permission_menus""#,
            r#"INSERT INTO "sys_permission_apis""#,
            r#"INSERT INTO "sys_permission_apis""#,
            "BEGIN",
            r#"DELETE FROM "sys_permissions""#,
            r#"DELETE FROM "sys_permission_apis""#,
            r#"DELETE FROM "sys_permission_menus""#,
            r#"DELETE FROM "sys_role_permissions""#,
            "COMMIT",
        ];
        assert_eq!(log.len(), shape.len(), "{log:?}");
        for (i, needle) in shape.iter().enumerate() {
            assert!(log[i].contains(needle), "statement {i}: {}", log[i]);
        }
        // The two bulk inserts read their ids back.
        assert!(log[3].contains("RETURNING"), "{}", log[3]);
        assert!(log[15].contains("RETURNING"), "{}", log[15]);

        let values: Vec<Vec<sea_orm::Value>> = stmts.iter().map(|(_, v)| v.clone()).collect();
        // The group truncate spares the sys module.
        assert_eq!(strings_of(&values[2]), ["sys"]);
        // The rebuilt groups: the uncategorized head, then the catalog,
        // each ON, sorted by position, created by the operator.
        let groups = strings_of(&values[3]);
        for want in ["未分类", "uncategorized", "System", "system", "ON"] {
            assert!(
                groups.contains(&want.to_string()),
                "{groups:?} lacks {want}"
            );
        }
        assert_eq!(ints_of(&values[3]), [7, 1, 7, 2]);
        // The update leg keeps the stored ids and moves the rows onto
        // the rebuilt groups.
        assert_eq!(ints_of(&values[5]), [101, 51]);
        assert!(strings_of(&values[5]).contains(&"User".to_string()));
        assert_eq!(ints_of(&values[10]), [101, 50]);
        assert!(strings_of(&values[10]).contains(&"Role".to_string()));
        // The update leg replaces the bindings whole: clear, then the
        // derived set.
        assert_eq!(ints_of(&values[6]), [51]);
        assert_eq!(ints_of(&values[7]), [0, 51, 11]);
        assert_eq!(ints_of(&values[8]), [51]);
        assert_eq!(ints_of(&values[9]), [0, 51, 2]);
        assert_eq!(ints_of(&values[11]), [50]);
        assert_eq!(ints_of(&values[12]), [0, 50, 13]);
        assert_eq!(ints_of(&values[13]), [50]);
        assert_eq!(ints_of(&values[14]), [0, 50, 1]);
        // The insert leg: the catalog permission and the two api-derived
        // codes, ON, tenant 0, grouped by module, created by the operator.
        let inserted = strings_of(&values[15]);
        for want in [
            "System",
            "system:dir",
            "UserCreate",
            "user:create",
            "OtherThingView",
            "other-thing:view",
        ] {
            assert!(
                inserted.contains(&want.to_string()),
                "{inserted:?} lacks {want}"
            );
        }
        assert_eq!(inserted.iter().filter(|s| *s == "ON").count(), 3);
        assert_eq!(ints_of(&values[15]), [7, 0, 101, 7, 0, 101, 7, 0, 100]);
        // …then their bindings: the menu-derived one binds its menu, the
        // api-derived ones their api.
        assert_eq!(ints_of(&values[16]), [0, 200, 3]);
        assert_eq!(ints_of(&values[17]), [0, 201, 12]);
        assert_eq!(ints_of(&values[18]), [0, 202, 14]);
        // The stale code goes with every derived binding and grant.
        for (i, v) in values[20..=23].iter().enumerate() {
            assert_eq!(ints_of(v), [99], "statement {}", i + 20);
        }
    }

    #[tokio::test]
    async fn sync_derives_codes_groups_and_bindings_from_the_menu_shapes() {
        let state = state_of(shape_steps());
        // An operator-less run records no creator.
        sync_permissions(&state.db, None).await.unwrap();
        let stmts = statements(&state.db);
        let log: Vec<&str> = stmts.iter().map(|(sql, _)| sql.as_str()).collect();
        assert_eq!(log.len(), 13, "{log:?}");
        let shape = [
            r#"FROM "sys_menus""#,
            r#"FROM "sys_apis""#,
            r#"DELETE FROM "sys_permission_groups""#,
            r#"INSERT INTO "sys_permission_groups""#,
            r#"FROM "sys_permissions""#,
            r#"INSERT INTO "sys_permissions""#,
            r#"INSERT INTO "sys_permission_menus""#,
            r#"INSERT INTO "sys_permission_menus""#,
            r#"INSERT INTO "sys_permission_menus""#,
            r#"INSERT INTO "sys_permission_menus""#,
            r#"INSERT INTO "sys_permission_menus""#,
            r#"INSERT INTO "sys_permission_menus""#,
            r#"INSERT INTO "sys_permission_apis""#,
        ];
        for (i, needle) in shape.iter().enumerate() {
            assert!(log[i].contains(needle), "statement {i}: {}", log[i]);
        }
        let values: Vec<Vec<sea_orm::Value>> = stmts.iter().map(|(_, v)| v.clone()).collect();
        // The groups: the uncategorized head, then each catalog in menu
        // order — the slash-less catalog lands in the default module. No
        // creator is recorded for an operator-less run.
        let groups = strings_of(&values[3]);
        for want in [
            "未分类",
            "uncategorized",
            "Tools",
            "biz",
            "Settings",
            "settings",
        ] {
            assert!(
                groups.contains(&want.to_string()),
                "{groups:?} lacks {want}"
            );
        }
        assert_eq!(ints_of(&values[3]), [1, 2, 3]);
        // The path-less menu yields nothing; the BUTTON takes its keyword
        // action; the unknown type yields the bare base; the api code
        // takes its PascalCase name. A child groups under its catalog only
        // when the module (the second path segment) is the catalog's own.
        let inserted = strings_of(&values[5]);
        for want in [
            "Tools",
            "tool:dir",
            "Settings",
            "setting:dir",
            "Users",
            "user",
            "新增",
            "user:create",
            "Profile",
            "profile:view",
            "Jobs",
            "job:view",
            "UserView",
            "user:view",
        ] {
            assert!(
                inserted.contains(&want.to_string()),
                "{inserted:?} lacks {want}"
            );
        }
        assert_eq!(inserted.iter().filter(|s| *s == "ON").count(), 7);
        assert_eq!(ints_of(&values[5]), [0, 101, 0, 102, 0, 0, 0, 102, 0, 0]);
        // Every insert-leg permission binds its own derivation.
        assert_eq!(ints_of(&values[6]), [0, 200, 10]);
        assert_eq!(ints_of(&values[7]), [0, 201, 8]);
        assert_eq!(ints_of(&values[8]), [0, 202, 7]);
        assert_eq!(ints_of(&values[9]), [0, 203, 6]);
        assert_eq!(ints_of(&values[10]), [0, 204, 9]);
        assert_eq!(ints_of(&values[11]), [0, 205, 11]);
        assert_eq!(ints_of(&values[12]), [0, 206, 11]);
    }

    #[tokio::test]
    async fn sync_with_every_stored_code_merged_skips_the_cascade() {
        // The baseline holds exactly the two view codes: both update in
        // place, nothing is stale, and the cascade delete never runs.
        let mut steps = merge_steps();
        steps.truncate(19);
        steps[4] = Step::Rows(vec![row(perm(50, "role:view")), row(perm(51, "user:view"))]);
        let state = state_of(steps);
        sync_permissions(&state.db, Some(7)).await.unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 19, "{log:?}");
        assert!(log[18].starts_with(r#"INSERT INTO "sys_permission_apis""#));
        assert!(!log.iter().any(|s| s.contains("sys_role_permissions")));
    }

    #[tokio::test]
    async fn sync_without_any_derivable_permission_refuses_after_the_group_rebuild() {
        // No enabled menu or api: the uncategorized head still rebuilds
        // the groups, then the empty derivation is a bad request.
        let state = state_of(vec![
            Step::Rows(vec![]),
            Step::Rows(vec![]),
            Step::Exec,
            Step::Rows(vec![row(group(1, "未分类", "uncategorized"))]),
        ]);
        let err = sync_permissions(&state.db, Some(7)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "invalid parameter")
        );
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 4, "{log:?}");
        assert!(log[2].starts_with(r#"DELETE FROM "sys_permission_groups""#));
        assert!(log[3].starts_with(r#"INSERT INTO "sys_permission_groups""#));
    }

    #[tokio::test]
    async fn sync_propagates_every_statement_failure_as_internal() {
        // (the failing statement of the full merge, how it fails).
        let cases = vec![
            (0, Step::QErr),         // the menu scan
            (1, Step::QErr),         // the api scan
            (2, Step::EErr),         // the group truncate
            (3, Step::QErr),         // the group rebuild
            (4, Step::QErr),         // the baseline
            (5, Step::QErr),         // UpdateForSync
            (5, Step::Rows(vec![])), // the update answering no row
            (6, Step::EErr),         // the api bindings not cleared
            (7, Step::QErr),         // the api binding insert
            (8, Step::EErr),         // the menu bindings not cleared
            (9, Step::QErr),         // the menu binding insert
            (10, Step::QErr),        // the second UpdateForSync
            (15, Step::QErr),        // the bulk insert
            (16, Step::QErr),        // the insert-leg menu binding
            (17, Step::QErr),        // the insert-leg api binding
            (18, Step::QErr),        // the insert-leg api binding
            (19, Step::EErr),        // the cascade: the rows
            (20, Step::EErr),        // …the api bindings
            (21, Step::EErr),        // …the menu bindings
            (22, Step::EErr),        // …the role grants
        ];
        for (at, failure) in cases {
            let mut steps = merge_steps();
            steps[at] = failure;
            let state = state_of(steps);
            let err = sync_permissions(&state.db, Some(7)).await.unwrap_err();
            assert_eq!(err.code(), tonic::Code::Internal, "statement {at}");
            // The pipeline stops at the failing statement (cascade wraps in BEGIN/ROLLBACK).
            let expected = if at >= 19 { at + 3 } else { at + 1 };
            assert_eq!(sql_log(&state.db).len(), expected, "statement {at}");
        }
    }

    // ── ComposeMenuPaths ─────────────────────────────────────────────

    #[test]
    fn compute_menu_path_answers_empty_for_an_unknown_id_and_reads_the_memo() {
        let lookup = HashMap::from([(1, (0, "root".to_string()))]);
        let mut memo = HashMap::new();
        let mut seen = HashSet::new();
        // An id off the lookup composes to nothing, and remembers so.
        assert_eq!(compute_menu_path(9, &lookup, &mut memo, &mut seen), "");
        assert_eq!(memo.get(&9).map(String::as_str), Some(""));
        // The memo answers before the lookup is consulted.
        memo.insert(1, "cached".to_string());
        assert_eq!(
            compute_menu_path(1, &lookup, &mut memo, &mut seen),
            "cached"
        );
        assert!(seen.is_empty());
    }

    // ── ConvertCode ──────────────────────────────────────────────────

    #[test]
    fn convert_menu_code_skips_blank_segments_and_suffixes_only_known_types() {
        // Blank segments never enter the code; segments trim.
        assert_eq!(
            convert_menu_code("/a//b", "", "MENU").as_deref(),
            Some("b:view")
        );
        assert_eq!(
            convert_menu_code("/a/ b /c", "", "MENU").as_deref(),
            Some("b:c:view")
        );
        // An unknown menu type yields the bare base (no action suffix).
        assert_eq!(convert_menu_code("/x/y", "", "WEIRD").as_deref(), Some("y"));
        // A path whose segments all drop leaves the bare action.
        assert_eq!(
            convert_menu_code("/users/:id", "", "CATALOG").as_deref(),
            Some(":dir")
        );
    }

    // ── buttonAction / matchAnyKeyword / tokenize ────────────────────

    #[test]
    fn button_action_falls_back_to_act_and_orders_the_keyword_families() {
        // A titled button with no keyword is the generic action.
        assert_eq!(button_action("Search"), "act");
        assert_eq!(button_action("Search User"), "act");
        // The families are consulted add → edit → delete → import →
        // export; the first hit wins.
        assert_eq!(button_action("Add Edit"), "create");
        assert_eq!(button_action("Edit Delete"), "edit");
        assert_eq!(button_action("Delete Export"), "delete");
        assert_eq!(button_action("Import Export"), "import");
        assert_eq!(button_action("ExportImport"), "import");
        // The English keywords match as token prefixes.
        assert_eq!(button_action("Create Copy"), "create");
        assert_eq!(button_action("Update Profile"), "edit");
        assert_eq!(button_action("Remove Item"), "delete");
        assert_eq!(button_action("Download Report"), "export");
        assert_eq!(button_action("Upload CSV"), "act");
    }

    #[test]
    fn match_any_keyword_matches_tokens_by_equality_or_prefix_then_substring() {
        assert!(match_any_keyword("user-export", &["export"]));
        assert!(match_any_keyword("exporting", &["export"]));
        // No token matches: the substring fallback decides.
        assert!(match_any_keyword("一键导出", &["导出"]));
        assert!(!match_any_keyword("nothing here", &["export"]));
        assert!(!match_any_keyword("export", &[]));
        assert!(!match_any_keyword("", &["export"]));
        // The tokens fold case; the substring fallback does not.
        assert!(match_any_keyword("CSV", &["csv"]));
    }

    #[test]
    fn tokenize_splits_on_non_alphanumerics_and_lowercases() {
        assert_eq!(tokenize("Hello, World! 42"), ["hello", "world", "42"]);
        assert_eq!(tokenize("新增"), ["新增"]);
        assert_eq!(tokenize("a--b__c"), ["a", "b", "c"]);
        assert_eq!(tokenize("x-"), ["x"]);
        assert_eq!(tokenize("..."), Vec::<String>::new());
        assert_eq!(tokenize(""), Vec::<String>::new());
    }

    // ── MenuPathToModuleName ─────────────────────────────────────────

    #[test]
    fn menu_path_to_module_name_trims_the_segment() {
        assert_eq!(menu_path_to_module_name(" / admin /x"), "admin");
    }

    // ── ApiPermissionConverter ───────────────────────────────────────

    #[test]
    fn api_path_to_resource_takes_the_first_segment_singularized() {
        let cases = [
            ("empty", "", ""),
            ("whitespace only", "   ", ""),
            ("slash only", "/", ""),
            ("only a param", "/v1/{id}", ""),
            ("users", "/v1/users", "user"),
            ("users with param", "/v1/users/{id}", "user"),
            ("nested", "/api/v1/admin/settings", "admin"),
            ("hyphen", "/v1/user-groups", "user-group"),
            ("colon", "/admin/v1/tasks:type-names", "task"),
            ("version mid path stays", "/admin/v1/x", "x"),
        ];
        for (name, input, want) in cases {
            assert_eq!(api_path_to_resource(input), want, "{name}");
        }
    }

    #[test]
    fn strip_version_prefix_handles_the_edge_shapes() {
        let cases = [
            ("whitespace", "   ", ""),
            ("uppercase version", "/V1/users", "users"),
            (
                "version at index two stays",
                "/admin/x/v1/y",
                "admin/x/v1/y",
            ),
            ("mid-path api dropped", "/v1/api/x", "x"),
            ("double api", "/api/api/v1/x", "x"),
            ("minor version uppercase", "/api/V2.1/x", "x"),
            ("version-like word stays", "/videos/x", "videos/x"),
            ("no leading slash", "admin/settings", "admin/settings"),
            ("trailing api dropped", "/v1/api", ""),
            ("api alone", "/api", ""),
        ];
        for (name, input, want) in cases {
            assert_eq!(strip_version_prefix(input), want, "{name}");
        }
    }

    #[test]
    fn is_version_segment_rejects_malformed_versions() {
        assert!(is_version_segment("v0"));
        assert!(is_version_segment("v0.0"));
        assert!(is_version_segment("V1.9"));
        assert!(!is_version_segment("v1."));
        assert!(!is_version_segment("v.1"));
        assert!(!is_version_segment("vv1"));
        assert!(!is_version_segment("v1a"));
        assert!(!is_version_segment("v-1"));
    }

    #[test]
    fn is_param_segment_rejects_nested_braces_and_short_segments() {
        assert!(!is_param_segment("{"));
        assert!(!is_param_segment("{a{b}"));
        assert!(!is_param_segment("{a}b}"));
        assert!(is_param_segment("{a-b_c.d}"));
        assert!(is_param_segment("{ a }"));
    }

    #[test]
    fn remove_path_params_keeps_non_param_braced_segments() {
        let cases = [
            ("whitespace", "   ", ""),
            ("param with inner spaces", "/users/{a b}/x", "users/x"),
            (
                "nested braces are not a param",
                "/users/{a}{b}/x",
                "users/{a}{b}/x",
            ),
            ("unbalanced brace stays", "/users/{id", "users/{id"),
        ];
        for (name, input, want) in cases {
            assert_eq!(remove_path_params(input), want, "{name}");
        }
    }

    #[test]
    fn singularize_segments_passes_through_blank_and_separator_only_input() {
        assert_eq!(singularize_segments("   "), "   ");
        assert_eq!(singularize_segments("::"), "::");
        assert_eq!(singularize_segments("-"), "-");
    }

    #[test]
    fn flush_token_singularizes_a_pending_token_or_does_nothing() {
        let (mut token, mut out) = ("users".to_string(), String::new());
        flush_token(&mut token, &mut out);
        assert_eq!((token.as_str(), out.as_str()), ("", "user"));
        let (mut token, mut out) = (String::new(), "x".to_string());
        flush_token(&mut token, &mut out);
        assert_eq!((token.as_str(), out.as_str()), ("", "x"));
    }

    // ── stringcase.ToPascalCase ──────────────────────────────────────

    #[test]
    fn split_words_keeps_alphanumeric_runs_whole() {
        assert_eq!(split_words("a1b c2d"), ["a", "1", "b", "c", "2", "d"]);
        assert_eq!(split_words("你好 world"), ["你好", "world"]);
    }

    #[test]
    fn split_camel_word_reads_digit_runs_and_acronyms() {
        assert_eq!(split_camel_word("42abc"), ["42", "abc"]);
        assert_eq!(split_camel_word("user42x"), ["user", "42", "x"]);
        assert_eq!(
            split_camel_word("XMLHttpRequest"),
            ["XML", "Http", "Request"]
        );
        assert_eq!(split_camel_word("A"), ["A"]);
        assert_eq!(split_camel_word("HTTP"), ["HTTP"]);
        assert_eq!(split_camel_word("v2beta"), ["v", "2", "beta"]);
        assert_eq!(split_camel_word(""), Vec::<String>::new());
        // The reader keys off the second rune: a lowercase rune followed
        // by an uppercase run reads as one word (the reference's
        // readWord verbatim).
        assert_eq!(split_camel_word("aB"), ["aB"]);
    }

    #[test]
    fn pascal_case_trims_and_titles_the_digit_words() {
        assert_eq!(pascal_case("  hello world  "), "HelloWorld");
        assert_eq!(pascal_case("__"), "");
        assert_eq!(pascal_case("a1b c2d"), "A1BC2D");
    }

    // ── inflection.Singular ─────────────────────────────────────────

    #[test]
    fn title_word_uppercases_the_first_char_only() {
        assert_eq!(title_word(""), "");
        assert_eq!(title_word("abc"), "Abc");
        assert_eq!(title_word("mEn"), "MEn");
        assert_eq!(title_word("élan"), "Élan");
    }

    #[test]
    fn alt_match_len_matches_literals_char_sets_and_negated_sets_per_case_mode() {
        use CaseMode::{Exact, Fold, Upper};
        // A position off a char boundary never matches.
        assert_eq!(alt_match_len("é", 1, &Alt::Lit("x"), Exact), None);
        // Literals: the upper variant matches the uppercased literal
        // only, exact is verbatim, fold ignores case.
        assert_eq!(
            alt_match_len("Statuses", 0, &Alt::Lit("status"), Upper),
            None
        );
        assert_eq!(
            alt_match_len("Statuses", 0, &Alt::Lit("status"), Exact),
            None
        );
        assert_eq!(
            alt_match_len("Statuses", 0, &Alt::Lit("status"), Fold),
            Some(6)
        );
        assert_eq!(
            alt_match_len("STATUS", 0, &Alt::Lit("status"), Upper),
            Some(6)
        );
        // A character set takes one char from the set (the upper mode
        // consults the uppercased set).
        assert_eq!(alt_match_len("t", 0, &Alt::CharsAny("ti"), Upper), None);
        assert_eq!(alt_match_len("T", 0, &Alt::CharsAny("ti"), Upper), Some(1));
        assert_eq!(alt_match_len("t", 0, &Alt::CharsAny("ti"), Exact), Some(1));
        assert_eq!(alt_match_len("T", 0, &Alt::CharsAny("ti"), Exact), None);
        assert_eq!(alt_match_len("T", 0, &Alt::CharsAny("ti"), Fold), Some(1));
        // An exhausted word has no character to offer.
        assert_eq!(alt_match_len("", 0, &Alt::CharsAny("ti"), Exact), None);
        // A negated set takes one char outside the set.
        assert_eq!(alt_match_len("f", 0, &Alt::CharsNot("f"), Exact), None);
        assert_eq!(alt_match_len("g", 0, &Alt::CharsNot("f"), Exact), Some(1));
        assert_eq!(alt_match_len("F", 0, &Alt::CharsNot("f"), Exact), Some(1));
        assert_eq!(alt_match_len("F", 0, &Alt::CharsNot("f"), Fold), None);
        assert_eq!(alt_match_len("F", 0, &Alt::CharsNot("f"), Upper), None);
        assert_eq!(alt_match_len("G", 0, &Alt::CharsNot("f"), Upper), Some(1));
    }

    #[test]
    fn match_lit_reads_the_empty_literal_and_the_case_modes() {
        use CaseMode::{Exact, Fold, Upper};
        assert_eq!(match_lit("abc", 0, "", Exact), Some(0));
        assert_eq!(match_lit("é", 1, "a", Exact), None);
        assert_eq!(match_lit("ABC", 0, "abc", Exact), None);
        assert_eq!(match_lit("ABC", 0, "abc", Upper), Some(3));
        assert_eq!(match_lit("AbC", 0, "abc", Fold), Some(3));
        assert_eq!(match_lit("AbC", 0, "abc", Upper), None);
        assert_eq!(match_lit("abc", 1, "bc", Exact), Some(2));
        assert_eq!(match_lit("abc", 0, "abcd", Exact), None);
    }

    #[test]
    fn rule_try_scans_for_the_group_then_the_literals() {
        use CaseMode::{Exact, Upper};
        let rules = regular_rules();
        let rule = |name: &str| {
            rules
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, r)| r)
                .unwrap()
        };
        // (database)s$ → database; the scan finds the group mid-word,
        // the end anchor holds.
        assert_eq!(
            rule_try("databases", Exact, rule("db")).as_deref(),
            Some("database")
        );
        assert_eq!(
            rule_try("mydatabases", Exact, rule("db")).as_deref(),
            Some("mydatabase")
        );
        assert_eq!(rule_try("databasex", Exact, rule("db")), None);
        // (alias|status)(es)?$ with the optional group present or absent.
        assert_eq!(
            rule_try("aliases", Exact, rule("alias")).as_deref(),
            Some("alias")
        );
        assert_eq!(
            rule_try("alias", Exact, rule("alias")).as_deref(),
            Some("alias")
        );
        assert_eq!(
            rule_try("status", Exact, rule("alias")).as_deref(),
            Some("status")
        );
        assert_eq!(
            rule_try("ALIASES", Upper, rule("alias")).as_deref(),
            Some("ALIAS")
        );
        // A required second group must be there.
        assert_eq!(
            rule_try("octopi", Exact, rule("octop")).as_deref(),
            Some("octopus")
        );
        assert_eq!(rule_try("octop", Exact, rule("octop")), None);
        // The anchored (m|l)ice rule reads from the start only.
        assert_eq!(
            rule_try("mice", Exact, rule("mlouse")).as_deref(),
            Some("mouse")
        );
        assert_eq!(rule_try("helmice", Exact, rule("mlouse")), None);
        // A scan across a multibyte char skips the off-boundary starts.
        assert_eq!(rule_try("数据库", Exact, rule("s")), None);
    }

    #[test]
    fn the_special_rules_match_their_whole_word_shapes_per_case_mode() {
        use CaseMode::{Exact, Fold, Upper};
        // ^(ox)en — a prefix replacement.
        assert_eq!(rule_oxen("ox", Exact), None);
        assert_eq!(rule_oxen("oxen", Exact).as_deref(), Some("ox"));
        assert_eq!(rule_oxen("oxenman", Exact).as_deref(), Some("oxman"));
        assert_eq!(rule_oxen("OXEN", Upper).as_deref(), Some("OX"));
        assert_eq!(rule_oxen("Oxen", Fold).as_deref(), Some("Ox"));
        assert_eq!(rule_oxen("oxen", Upper), None);
        assert_eq!(rule_oxen("axen", Exact), None);
        // ^(a)x[ie]s$ — whole-word only.
        assert_eq!(rule_axis("axes", Exact).as_deref(), Some("axis"));
        assert_eq!(rule_axis("axIs", Exact), None);
        assert_eq!(rule_axis("AxIs", Fold).as_deref(), Some("Axis"));
        assert_eq!(rule_axis("AXES", Upper).as_deref(), Some("AXIS"));
        assert_eq!(rule_axis("axess", Exact), None);
        assert_eq!(rule_axis("oxes", Exact), None);
        // ([^aeiouy]|qu)ies$ — the qu branch first, then the consonant.
        assert_eq!(
            rule_not_vowel_qu_ies("quies", Exact).as_deref(),
            Some("quy")
        );
        assert_eq!(
            rule_not_vowel_qu_ies("soliloquies", Exact).as_deref(),
            Some("soliloquy")
        );
        assert_eq!(rule_not_vowel_qu_ies("QUies", Fold).as_deref(), Some("QUy"));
        assert_eq!(
            rule_not_vowel_qu_ies("QUERIES", Upper).as_deref(),
            Some("QUERY")
        );
        assert_eq!(
            rule_not_vowel_qu_ies("flies", Exact).as_deref(),
            Some("fly")
        );
        assert_eq!(
            rule_not_vowel_qu_ies("FLIES", Upper).as_deref(),
            Some("FLY")
        );
        assert_eq!(rule_not_vowel_qu_ies("Flies", Upper), None);
        // A vowel is excluded; too short; no -ies tail.
        assert_eq!(rule_not_vowel_qu_ies("aies", Exact), None);
        assert_eq!(rule_not_vowel_qu_ies("ies", Exact), None);
        assert_eq!(rule_not_vowel_qu_ies("quie", Exact), None);
    }

    #[test]
    fn singular_word_walks_the_special_rules_and_the_case_variants() {
        let cases = [
            // The qu-ies and consonant-ies rules.
            ("queries", "query"),
            ("soliloquies", "soliloquy"),
            ("flies", "fly"),
            ("Flies", "Fly"),
            ("FLIES", "FLY"),
            // ^(ox)en and ^(a)x[ie]s in every case variant.
            ("OXEN", "OX"),
            ("Oxen", "Ox"),
            ("AXES", "AXIS"),
            ("AxIs", "Axis"),
            // The required / optional second groups.
            ("octopus", "octopus"),
            ("octopi", "octopus"),
            ("viri", "virus"),
            ("octop", "octop"),
            ("crises", "crisis"),
            ("testes", "testis"),
            ("diagnoses", "diagnosis"),
            ("aliases", "alias"),
            ("bus", "bus"),
            ("buses", "bus"),
            // The anchored and set-based rules.
            ("mice", "mouse"),
            ("lice", "louse"),
            ("shoes", "shoe"),
            ("oes", "o"),
            ("boxes", "box"),
            ("churches", "church"),
            ("scarves", "scarf"),
            ("wolves", "wolf"),
            ("hives", "hive"),
            ("tives", "tive"),
            ("media", "medium"),
            ("TIA", "TIUM"),
            ("tA", "tum"),
            ("aVes", "afe"),
            ("MoviES", "Movie"),
            ("NEWS", "NEWS"),
            // The uppercase / title-case irregular variants.
            ("MEN", "MAN"),
            ("Sexes", "Sex"),
            ("MOVES", "MOVE"),
            ("supermen", "superman"),
            // Multibyte input: a trailing s still drops.
            ("用户s", "用户"),
        ];
        for (word, want) in cases {
            assert_eq!(singular_word(word), want, "{word}");
        }
    }
}
