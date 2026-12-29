//! The edits the guard refused the connected coding tools: what they reached for, whether the map or the code joins it to
//! what they may change, and letting such a file in.

use crate::app::app;
use crate::engine;
use crate::json::Take;
use crate::model::map::MapData;
use crate::tr::joined;
use crate::ui::kit::{self, LabelExt};
use crate::{args, col, records, tr, wrap};
use adw::prelude::*;
use std::rc::Rc;

records! {
    Pending { count: usize, connected_count: Option<usize>, connected: Vec<BlockedFile>, other: Vec<BlockedFile> }
    BlockedFile { file: String, count: usize, ops: Vec<String>, via: Option<String>, can_allow: bool }
    Approval { file: String, detail: String }
    Blocked { blocked: Option<Pending>, widened: Vec<Approval>, widened_count: usize }
}

pub async fn read(
    d: &MapData,
    more: &[&str],
    reason: Option<String>,
) -> Result<Option<Blocked>, String> {
    let mut args = Vec::from(args!["--repo", d.repo(), "blocked"]);
    args.extend(more.iter().map(|a| (*a).to_owned()));
    if reason.is_some() {
        args.push("--reason-stdin".into());
    }
    let review = Blocked::take(engine::query_with_input(&d.path, &args, reason).await?);
    Ok((review.blocked.is_some() || !review.widened.is_empty()).then_some(review))
}

pub fn card(d: &Rc<MapData>, review: &Blocked) -> gtk::Widget {
    let cards = col![12];
    if let Some(b) = &review.blocked {
        cards.append(&pending(d, b));
    }
    if !review.widened.is_empty() {
        let all = col![10; kit::strong(&tr!("viewer-widened-title"))];
        for file in &review.widened {
            all.append(
                &col![2; kit::mono(&file.file).selectable(), kit::hint(&file.detail).selectable()],
            );
        }
        if review.widened_count > review.widened.len() {
            all.append(&kit::hint(&tr!(
                "oneshot-problems-more",
                count = review.widened_count - review.widened.len()
            )));
        }
        cards.append(&kit::card(&all));
    }
    cards.upcast()
}

/// All of them, with a button on each file that can be let in.
fn pending(d: &Rc<MapData>, b: &Pending) -> gtk::Widget {
    let count = tr!(
        "blocked-files",
        count = b.count,
        connected = b.connected_count.unwrap_or(b.connected.len())
    );
    let at = d.clone();
    let clear = kit::ghost_slow("edit-clear-symbolic", &tr!("blocked-clear"), move || {
        let at = at.clone();
        async move { change(&at, &["--clear"], None, None).await }
    });
    kit::tip(&clear, &tr!("blocked-clear-tip"));
    let all = col![10; kit::split(&col![2; kit::strong(&tr!("blocked-title")), kit::hint(&count)], &clear)];
    for (tone, title, files) in [
        ("warn", "viewer-blocked-connected", &b.connected),
        ("", "viewer-blocked-other", &b.other),
    ] {
        if files.is_empty() {
            continue;
        }
        all.append(&kit::tone(tone, &tr!(title)));
        for f in files {
            all.append(&row(d, f));
        }
    }
    all.append(&kit::hint(&tr!("viewer-blocked-note")));
    kit::card(&all).upcast()
}

fn op_name(op: &str) -> String {
    tr!(match op {
        "create" => "viewer-blocked-create",
        "delete" => "viewer-blocked-delete",
        "move" => "viewer-blocked-move",
        _ => "viewer-blocked-edit",
    })
}

fn row(d: &Rc<MapData>, f: &BlockedFile) -> gtk::Widget {
    let mut said = vec![
        joined(f.ops.iter().map(|op| op_name(op))),
        tr!("viewer-blocked-times", count = f.count),
    ];
    if let Some(via) = &f.via {
        said.push(tr!("viewer-blocked-via", name = via.as_str()));
    }
    let words = col![2; kit::mono(&f.file).selectable(), kit::hint(&said.join(" · "))];
    if !f.can_allow {
        return words.upcast();
    }
    let file = f.file.clone();
    let see = kit::ghost(
        "document-open-symbolic",
        &tr!("changes-open-file"),
        move || app().open_code_at(&file, 1),
    );
    let (at, file) = (d.clone(), f.file.clone());
    let label = tr!("blocked-reason-placeholder");
    let reason = kit::entry("", &label);
    reason.update_property(&[gtk::accessible::Property::Label(&label)]);
    words.append(&reason);
    let allow = kit::secondary_slow("list-add-symbolic", &tr!("blocked-allow"), move || {
        let (at, file) = (at.clone(), file.clone());
        let note = reason.text().trim().to_owned();
        let note = (!note.is_empty()).then_some(note);
        async move {
            change(
                &at,
                &[&format!("--allow={file}"), "--source=desktop"],
                Some(&file),
                note,
            )
            .await
        }
    });
    kit::tip(&allow, &tr!("blocked-allow-tip"));
    kit::split(&words, &wrap![&see, &allow]).upcast()
}

/// Changes the limit or the records, and shows what is left.
async fn change(
    d: &Rc<MapData>,
    what: &[&str],
    allowed: Option<&str>,
    reason: Option<String>,
) -> bool {
    let a = app();
    match read(d, what, reason).await {
        Ok(left) => {
            if a.data()
                .is_none_or(|current| current.path != d.path || current.repo() != d.repo())
            {
                return true;
            }
            if let Some(file) = allowed {
                a.message(&tr!("blocked-allowed", file = file), false);
            }
            a.pages().changes.set_blocked(d, left);
            true
        }
        Err(why) => {
            a.message(&why, true);
            false
        }
    }
}
