//! Plausible daemon notification fixtures for demo mode.

use crate::net::views::{NotificationData, NotificationsData};
use crate::net::{NetEvent, Topic};

pub(super) fn initial() -> NotificationsData {
    NotificationsData {
        items: vec![
            NotificationData {
                id: 1,
                kind: "info".into(),
                title: "Welcome to the demo".into(),
                body: "Daemon notifications appear here.".into(),
                worktree: Some("/home/demo/code/thegn/merry-stream".into()),
                repo: Some("thegn".into()),
                url: Some("https://example.com/demo".into()),
                created_at: 1_795_000_000,
                read: false,
            },
            NotificationData {
                id: 2,
                kind: "warn".into(),
                title: "Review requested".into(),
                body: "A change is ready for attention.".into(),
                worktree: None,
                repo: Some("demo-repo".into()),
                url: None,
                created_at: 1_795_000_060,
                read: false,
            },
        ],
        unread: 2,
        truncated: false,
    }
}

impl super::Demo {
    pub(super) fn mark_notification(&self, id: Option<i64>, req: u64, all: bool) {
        let mut view = self.notifications.borrow_mut();
        for item in &mut view.items {
            if all || id == Some(item.id) {
                item.read = true;
            }
        }
        view.unread = view.items.iter().filter(|item| !item.read).count() as u32;
        drop(view);
        self.publish_widget(&Topic::Notifications);
        self.sink.send(NetEvent::NotificationResult {
            req,
            all,
            id,
            result: Ok(()),
        });
    }
}
