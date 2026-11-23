//! Desktop notifications. Fire-and-forget on a short-lived thread so a slow
//! notification daemon can never stall the UI.

pub fn send(title: &str, body: &str) {
    let (title, body) = (title.to_string(), body.to_string());
    std::thread::spawn(move || {
        let _ = notify_rust::Notification::new().appname("ytgrab").summary(&title).body(&body).show();
    });
}
