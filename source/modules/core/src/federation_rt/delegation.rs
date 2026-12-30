//! 委派销账的链路与别名判定。只读取事件和映射快照，不负责修改连接状态。

use std::collections::HashMap;

/// 替换事件和重连后才出队的旧 Down 都不代表对端离线。
pub(super) fn is_peer_loss(reason: &str, node: &str, active: &[String]) -> bool {
    reason != "replaced by new link" && !active.iter().any(|id| id == node)
}

/// 配置名优先；清洗名、node_id 与显示名仅在归属唯一时可用于销账。
pub(super) fn delegation_aliases(
    node: &str,
    names: &HashMap<String, String>,
    displays: &HashMap<String, String>,
) -> Vec<String> {
    use agent_module_loop::federation::sanitize_peer_component as clean;
    let mut aliases = vec![node.to_owned()];
    for (name, id) in names {
        if id == node {
            aliases.extend([name.clone(), clean(name)]);
        }
    }
    if let Some(display) = displays.get(node) {
        aliases.extend([display.trim().to_owned(), clean(display)]);
    }
    aliases.retain(|alias| {
        if alias.is_empty() {
            return false;
        }
        if let Some(owner) = names.get(alias) {
            return owner == node;
        }
        !names
            .iter()
            .any(|(name, id)| id != node && (id == alias || clean(name) == *alias))
            && !displays.iter().any(|(id, display)| {
                id != node && (display.trim() == alias || clean(display) == *alias)
            })
    });
    aliases
}

#[cfg(test)]
mod tests {
    use super::{delegation_aliases, is_peer_loss, HashMap};

    #[test]
    fn queued_down_checks_the_whole_active_set_by_exact_id() {
        let active = ["node-10".into(), "node-1".into()];
        assert!(!is_peer_loss("EOF", "node-1", &active));
        assert!(is_peer_loss("EOF", "node", &active));
    }

    #[test]
    fn configured_name_beats_another_nodes_display_name() {
        let names = HashMap::from([("worker".into(), "a".into())]);
        let displays = HashMap::from([("b".into(), " worker ".into())]);
        let worker = "worker".to_owned();
        assert!(delegation_aliases("a", &names, &displays).contains(&worker));
        assert!(!delegation_aliases("b", &names, &displays).contains(&worker));
    }

    #[test]
    fn sanitized_display_collision_keeps_distinct_raw_names() {
        let displays: HashMap<String, String> = HashMap::from([
            ("a".into(), "gpu.box".into()),
            ("b".into(), "gpu box".into()),
        ]);
        for (node, display) in &displays {
            let aliases = delegation_aliases(node, &HashMap::new(), &displays);
            assert!(aliases.contains(display));
            assert!(!aliases.iter().any(|alias| alias == "gpu_box"));
        }
    }
}
