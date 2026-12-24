//! Where a drag in the Sources dock lands: one item, or a folder with all its items.
//! Items are `(id, folder)` pairs, front-most first, as the scene lists them.

use streamgg_engine::{FolderId, ItemId};

/// What is being dragged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dragged {
    Item(ItemId),
    Folder(FolderId),
}

/// Where a drop lands: gap `gap` in the item list (0 is before the front item), or `None` to leave
/// the dragged item where it is, and the folder the dragged item ends up in. A dragged folder
/// ignores `folder`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Drop {
    pub gap: Option<usize>,
    pub folder: Option<FolderId>,
}

/// The item order after a drop, front first, and the dragged item's folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub order: Vec<ItemId>,
    pub folder: Option<FolderId>,
}

/// The plan for a drop; `None` when it changes nothing.
pub fn plan_drop(
    items: &[(ItemId, Option<FolderId>)],
    dragged: Dragged,
    drop: Drop,
) -> Option<Plan> {
    let ids: Vec<ItemId> = items.iter().map(|(id, _)| *id).collect();
    match dragged {
        Dragged::Item(item) => {
            let from = ids.iter().position(|id| *id == item)?;
            let to = match drop.gap {
                None => from,
                Some(gap) if gap > from => gap - 1,
                Some(gap) => gap,
            };
            if to == from && items[from].1 == drop.folder {
                return None;
            }
            let mut order: Vec<ItemId> = ids.iter().copied().filter(|id| *id != item).collect();
            order.insert(to.min(order.len()), item);
            Some(Plan {
                order,
                folder: drop.folder,
            })
        }
        Dragged::Folder(folder) => {
            let members: Vec<ItemId> = items
                .iter()
                .filter(|(_, f)| *f == Some(folder))
                .map(|(id, _)| *id)
                .collect();
            let mut gap = drop.gap?;
            if members.is_empty() {
                return None;
            }
            // Folders do not nest: a gap inside another folder's items moves to that folder's start.
            if let Some(inside) = items.get(gap).and_then(|(_, f)| *f)
                && inside != folder
                && gap > 0
                && items[gap - 1].1 == Some(inside)
            {
                gap = items
                    .iter()
                    .position(|(_, f)| *f == Some(inside))
                    .unwrap_or(gap);
            }
            let mut order: Vec<ItemId> = items
                .iter()
                .filter(|(_, f)| *f != Some(folder))
                .map(|(id, _)| *id)
                .collect();
            let before = items[..gap.min(items.len())]
                .iter()
                .filter(|(_, f)| *f == Some(folder))
                .count();
            let at = (gap - before).min(order.len());
            order.splice(at..at, members);
            (order != ids).then_some(Plan {
                order,
                folder: Some(folder),
            })
        }
    }
}

/// The `(item, position)` moves (as `Engine::move_item` takes them, one after another) that turn
/// `current` into `order`.
pub fn moves_to(current: &[ItemId], order: &[ItemId]) -> Vec<(ItemId, u32)> {
    let mut list = current.to_vec();
    let mut moves = Vec::new();
    for (to, id) in order.iter().enumerate() {
        let Some(from) = list.iter().position(|each| each == id) else {
            continue;
        };
        if from == to {
            continue;
        }
        list.remove(from);
        list.insert(to, *id);
        moves.push((*id, to as u32));
    }
    moves
}

#[cfg(test)]
mod tests {
    use streamgg_engine::{FolderId, ItemId};

    use super::{Dragged, Drop, Plan, moves_to, plan_drop};

    fn items(folders: &[Option<u32>]) -> Vec<(ItemId, Option<FolderId>)> {
        folders
            .iter()
            .enumerate()
            .map(|(id, f)| (ItemId(id as u32), f.map(FolderId)))
            .collect()
    }

    fn plan(order: &[u32], folder: Option<u32>) -> Option<Plan> {
        Some(Plan {
            order: order.iter().map(|id| ItemId(*id)).collect(),
            folder: folder.map(FolderId),
        })
    }

    fn drop(gap: Option<usize>, folder: Option<u32>) -> Drop {
        Drop {
            gap,
            folder: folder.map(FolderId),
        }
    }

    #[test]
    fn an_item_takes_the_drop_gap_and_folder() {
        let list = items(&[Some(1), Some(1), None, None]);
        let item = |id| Dragged::Item(ItemId(id));
        assert_eq!(
            plan_drop(&list, item(3), drop(Some(1), Some(1))),
            plan(&[0, 3, 1, 2], Some(1))
        );
        assert_eq!(
            plan_drop(&list, item(0), drop(Some(4), None)),
            plan(&[1, 2, 3, 0], None)
        );
        assert_eq!(
            plan_drop(&list, item(2), drop(None, Some(1))),
            plan(&[0, 1, 2, 3], Some(1))
        );
        assert_eq!(plan_drop(&list, item(2), drop(Some(3), None)), None);
    }

    #[test]
    fn a_folder_moves_with_its_items_and_never_lands_in_another() {
        let list = items(&[Some(1), Some(1), None, Some(2), Some(2)]);
        let folder = |id| Dragged::Folder(FolderId(id));
        assert_eq!(
            plan_drop(&list, folder(1), drop(Some(3), None)),
            plan(&[2, 0, 1, 3, 4], Some(1))
        );
        // Gap 4 is between folder 2's items: the folder goes before them.
        assert_eq!(
            plan_drop(&list, folder(1), drop(Some(4), Some(2))),
            plan(&[2, 0, 1, 3, 4], Some(1))
        );
        assert_eq!(
            plan_drop(&list, folder(2), drop(Some(0), None)),
            plan(&[3, 4, 0, 1, 2], Some(2))
        );
        assert_eq!(plan_drop(&list, folder(1), drop(Some(1), Some(1))), None);
        assert_eq!(
            plan_drop(&items(&[None]), folder(1), drop(Some(0), None)),
            None
        );
    }

    #[test]
    fn moves_applied_in_turn_give_the_order() {
        let ids = |list: &[u32]| list.iter().map(|id| ItemId(*id)).collect::<Vec<_>>();
        let (current, order) = (ids(&[0, 1, 2, 3, 4]), ids(&[3, 4, 0, 1, 2]));
        let mut list = current.clone();
        for (id, to) in moves_to(&current, &order) {
            let from = list.iter().position(|each| *each == id).unwrap();
            list.remove(from);
            list.insert(to as usize, id);
        }
        assert_eq!(list, order);
        assert!(moves_to(&current, &current).is_empty());
    }
}
