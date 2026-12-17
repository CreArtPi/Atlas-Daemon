//! 插件依赖检查与加载顺序求解（FR-PLG-02）。
//!
//! 规则：
//! - 同一批插件中 ID 不得重复；
//! - 每个依赖必须已安装，且已安装版本满足依赖约束；
//! - 依赖必须先于依赖它的插件加载（Kahn 拓扑排序）；同时就绪的插件按 ID 字典序（确定性）；
//! - 检测到循环依赖时拒绝，并列出未排序的插件。

use std::collections::{BTreeMap, BTreeSet};

use crate::manifest::{PluginError, PluginManifest};

/// 计算加载顺序（依赖在前）；返回插件 ID 列表。
pub fn resolve_load_order(manifests: &[PluginManifest]) -> Result<Vec<String>, PluginError> {
    let mut by_id: BTreeMap<&str, &PluginManifest> = BTreeMap::new();
    for manifest in manifests {
        if by_id.insert(manifest.id.as_str(), manifest).is_some() {
            return Err(PluginError::Dependency(format!(
                "插件 ID 重复：`{}`",
                manifest.id
            )));
        }
    }

    // 依赖存在性与版本约束检查。
    for manifest in manifests {
        for dependency in &manifest.dependencies {
            let Some(installed) = by_id.get(dependency.id.as_str()) else {
                return Err(PluginError::Dependency(format!(
                    "插件 `{}` 缺少依赖 `{}`（要求 {}）",
                    manifest.id, dependency.id, dependency.requirement
                )));
            };
            if !dependency.requirement.matches(installed.version) {
                return Err(PluginError::Dependency(format!(
                    "插件 `{}` 要求依赖 `{}` 满足 {}，但已安装版本为 {}",
                    manifest.id, dependency.id, dependency.requirement, installed.version
                )));
            }
        }
    }

    // Kahn 拓扑排序：入度 = 依赖数量；就绪集合按 ID 字典序取最小。
    let mut indegree: BTreeMap<&str, usize> = manifests
        .iter()
        .map(|manifest| (manifest.id.as_str(), manifest.dependencies.len()))
        .collect();
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for manifest in manifests {
        for dependency in &manifest.dependencies {
            dependents
                .entry(dependency.id.as_str())
                .or_default()
                .push(manifest.id.as_str());
        }
    }
    let mut ready: BTreeSet<&str> = indegree
        .iter()
        .filter(|(_, degree)| **degree == 0)
        .map(|(id, _)| *id)
        .collect();
    let mut order: Vec<String> = Vec::with_capacity(manifests.len());
    while let Some(id) = ready.iter().next().copied() {
        ready.remove(id);
        order.push(id.to_owned());
        if let Some(dependent_ids) = dependents.get(id) {
            for dependent in dependent_ids {
                if let Some(degree) = indegree.get_mut(*dependent) {
                    *degree = degree.saturating_sub(1);
                    if *degree == 0 {
                        ready.insert(*dependent);
                    }
                }
            }
        }
    }

    if order.len() != manifests.len() {
        let mut remaining: Vec<&str> = manifests
            .iter()
            .map(|manifest| manifest.id.as_str())
            .filter(|id| !order.iter().any(|ordered| ordered == id))
            .collect();
        remaining.sort_unstable();
        return Err(PluginError::Dependency(format!(
            "检测到循环依赖（或依赖了循环中的插件），涉及：{}",
            remaining.join(", ")
        )));
    }
    Ok(order)
}
