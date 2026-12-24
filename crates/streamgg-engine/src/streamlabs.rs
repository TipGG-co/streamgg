//! Streamlabs Desktop scene collections, converted to the libobs JSON `collection::from_json` reads.
//!
//! Field names follow Streamlabs Desktop's `scene-collections/nodes/*.ts` (root schema 5) and the
//! conversion follows the Streamlabs importer in OBS Studio (`frontend/importers/sl.cpp`): a
//! Streamlabs file lists sources by id, so names are made unique and items are re-pointed by name.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::Error;
use crate::collection::unique_name;
use crate::model::{ImportNote, ImportNoteKind, Settings};

/// Streamlabs' `WidgetType` enum, by value.
const WIDGET_TYPES: [&str; 26] = [
    "AlertBox",
    "DonationGoal",
    "FollowerGoal",
    "SubscriberGoal",
    "BitGoal",
    "DonationTicker",
    "ChatBox",
    "EventList",
    "TipJar",
    "ViewerCount",
    "StreamBoss",
    "Credits",
    "SpinWheel",
    "SponsorBanner",
    "MediaShare",
    "SubGoal",
    "StarsGoal",
    "SupporterGoal",
    "CharityGoal",
    "Poll",
    "EmoteWall",
    "ChatHighlight",
    "SuperchatGoal",
    "GameWidget",
    "CustomWidget",
    "GamePulseWidget",
];

fn items(node: &Value) -> &[Value] {
    node["items"].as_array().map_or(&[], Vec::as_slice)
}

fn size(resolution: &Value) -> Option<Value> {
    let width = resolution["baseWidth"].as_u64().filter(|n| *n > 0)?;
    let height = resolution["baseHeight"].as_u64().filter(|n| *n > 0)?;
    Some(json!({ "width": width, "height": height }))
}

/// A scene item's placement as libobs writes it.
fn placement(item: &Value) -> Settings {
    let mut out = Map::new();
    out.insert("pos".into(), json!({ "x": item["x"], "y": item["y"] }));
    out.insert(
        "scale".into(),
        json!({ "x": item["scaleX"], "y": item["scaleY"] }),
    );
    out.insert("rot".into(), item["rotation"].clone());
    out.insert("visible".into(), item["visible"].clone());
    out.insert("bounds_type".into(), json!(0));
    out
}

/// Streamlabs for Windows has one "screen capture" source that is a game, monitor or window
/// capture depending on `capture_source_list`.
fn translate_screen_capture(settings: &mut Settings) -> Option<&'static str> {
    let list = settings.get("capture_source_list")?.as_str()?.to_owned();
    let (subtype, target) = list.split_once(':').unwrap_or((&list, ""));
    let obs_id = match subtype {
        "game" => "game_capture",
        "monitor" => {
            settings.insert("monitor".into(), json!(format!(":{target}")));
            "monitor_capture"
        }
        "window" => {
            let cursor = settings.remove("capture_cursor").unwrap_or(Value::Null);
            let window = settings
                .get("capture_window_line")
                .cloned()
                .unwrap_or(Value::Null);
            settings.insert("cursor".into(), cursor);
            settings.insert("window".into(), window);
            "window_capture"
        }
        _ => return None,
    };
    for key in [
        "auto_capture_rules_path",
        "auto_placeholder_image",
        "auto_placeholder_message",
        "capture_source_list",
        "capture_window_line",
    ] {
        settings.remove(key);
    }
    Some(obs_id)
}

pub(crate) fn to_obs_json(
    root: &Value,
    name: &str,
    notes: &mut Vec<ImportNote>,
) -> Result<Value, Error> {
    if root["nodeType"] != "RootNode" {
        return Err(Error::Collection(
            "the file is not a Streamlabs Desktop scene collection".into(),
        ));
    }

    let mut taken = HashSet::new();
    let mut unique = |original: &Value, fallback: &str| {
        let original = original.as_str().filter(|name| !name.is_empty());
        let name = unique_name(original.unwrap_or(fallback), |name| taken.contains(name));
        taken.insert(name.clone());
        name
    };

    let mut out_sources = Vec::new();
    let mut source_names = HashMap::new();
    for source in items(&root["sources"]) {
        let name = unique(&source["name"], "Source");
        let mut settings = source["settings"].as_object().cloned().unwrap_or_default();
        let mut obs_id = source["type"].as_str().unwrap_or_default();
        if obs_id == "screen_capture" {
            obs_id = translate_screen_capture(&mut settings).unwrap_or(obs_id);
        }

        if source["propertiesManager"] == "widget" {
            let widget = source["propertiesManagerSettings"]["widgetType"]
                .as_u64()
                .and_then(|n| WIDGET_TYPES.get(n as usize))
                .unwrap_or(&"widget");
            notes.push(ImportNote {
                kind: ImportNoteKind::StreamlabsWidget,
                subject: name.clone(),
                detail: (*widget).to_owned(),
            });
        }

        let filters: Vec<Value> = items(&source["filters"])
            .iter()
            .map(|filter| {
                json!({
                    "name": filter["name"],
                    "id": filter["type"],
                    "settings": filter["settings"],
                    "enabled": filter["enabled"],
                })
            })
            .collect();
        let sync = &source["syncOffset"];
        let sync_ns =
            sync["sec"].as_f64().unwrap_or(0.0) * 1e9 + sync["nsec"].as_f64().unwrap_or(0.0);

        if let Some(id) = source["id"].as_str() {
            source_names.insert(id, name.clone());
        }
        out_sources.push(json!({
            "name": name,
            "id": obs_id,
            "settings": settings,
            "volume": source["volume"].as_f64().unwrap_or(1.0),
            "muted": source["muted"].as_bool().unwrap_or(false),
            "monitoring_type": source["monitoringType"].as_i64().unwrap_or(0),
            "sync": sync_ns as i64,
            "filters": filters,
        }));
    }

    let node_maps = &root["nodeMap"]["sceneNodeMaps"];
    let mut scene_order = Vec::new();
    let mut current_scene = Value::Null;
    for scene in items(&root["scenes"]) {
        let name = unique(&scene["name"], "Scene");
        let nodes = items(&scene["sceneItems"]);
        let is_item = |node: &&Value| node["sceneNodeType"] == "item";
        let is_vertical = |node: &Value| node["display"] == "vertical";
        // Dual output keeps a second, vertical item per source and maps horizontal id → vertical id.
        let node_map = scene["id"].as_str().map(|id| &node_maps[id]);
        let mut unpaired: Vec<&Value> = nodes
            .iter()
            .filter(is_item)
            .filter(|node| is_vertical(node))
            .collect();

        let convert = |item: &Value, vertical: Option<&Value>, visible: bool| {
            let source = item["sourceId"]
                .as_str()
                .and_then(|id| source_names.get(id));
            let mut out = placement(item);
            if !visible {
                out.insert("visible".into(), json!(false));
            }
            // An item whose source is gone keeps an empty name; the loader reports and skips it.
            out.insert("name".into(), json!(source));
            out.insert("locked".into(), json!(item["locked"] == true));
            for edge in ["left", "top", "right", "bottom"] {
                out.insert(format!("crop_{edge}"), item["crop"][edge].clone());
            }
            if let Some(vertical) = vertical {
                out.insert(
                    "private_settings".into(),
                    json!({ "streamgg_vertical": placement(vertical) }),
                );
            }
            Value::Object(out)
        };

        // Streamlabs saves nodes back to front, the order libobs uses.
        let mut out_items = Vec::new();
        for item in nodes
            .iter()
            .filter(is_item)
            .filter(|node| !is_vertical(node))
        {
            let partner_id = item["id"]
                .as_str()
                .and_then(|id| node_map.map(|map| &map[id]))
                .filter(|id| id.is_string());
            let partner = partner_id.and_then(|id| {
                let index = unpaired.iter().position(|node| node["id"] == *id)?;
                Some(unpaired.remove(index))
            });
            out_items.push(convert(item, partner, true));
        }
        // A vertical item without a horizontal partner shows on the vertical canvas only.
        out_items.extend(
            unpaired
                .iter()
                .map(|item| convert(item, Some(*item), false)),
        );
        for (id, item) in out_items.iter_mut().enumerate() {
            item["id"] = json!(id + 1);
        }

        if scene["active"] == true {
            current_scene = json!(name);
        }
        scene_order.push(json!({ "name": name }));
        out_sources.push(json!({
            "name": name,
            "id": "scene",
            "settings": { "items": out_items, "id_counter": out_items.len() },
        }));
    }

    let transitions = &root["transitions"];
    let listed = transitions["transitions"].as_array();
    let current_transition = listed.into_iter().flatten().find(|transition| {
        transition["id"].is_string() && transition["id"] == transitions["defaultTransitionId"]
    });
    let out_transitions: Vec<Value> = listed
        .into_iter()
        .flatten()
        .map(|transition| {
            json!({
                "name": transition["name"],
                "id": transition["type"],
                "settings": transition["settings"],
            })
        })
        .collect();

    let resolutions = &root["baseResolutions"];
    let canvas = size(&resolutions["horizontal"]).or_else(|| size(&root["baseResolution"]));
    let vertical_canvas = (root["dualOutputMode"] == true)
        .then(|| size(&resolutions["vertical"]))
        .flatten();

    Ok(json!({
        "name": name,
        "sources": out_sources,
        "scene_order": scene_order,
        "current_scene": current_scene.clone(),
        "current_program_scene": current_scene,
        "transitions": out_transitions,
        "current_transition": current_transition.map(|transition| &transition["name"]),
        "transition_duration": current_transition.map(|transition| &transition["duration"]),
        "streamgg": { "canvas": canvas, "vertical_canvas": vertical_canvas },
    }))
}
