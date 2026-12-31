//! The pages that link the open library to a server ([`crate::link`] does it): the account, or only
//! its password where an earlier link was cut, and then the recovery key.
//!
//! The library's page says how far a link got, and leads here.

use std::sync::Arc;

use capsule_i18n::Value;
use capsule_library::lifecycle::Workspace;
use capsule_sdk::recovery::MintedSecret;
use gtk4::prelude::*;
use gtk4::subclass::prelude::ObjectSubclassIsExt;
use gtk4::{gio, glib};
use libadwaita as adw;
use libadwaita::prelude::*;
use zeroize::Zeroizing;

use super::{
    Passphrase, Window, boxed_list, column, field, name_inside, narrow, notice, page, paragraph,
    pill, show_notice, spinner,
};
use crate::library;
use crate::link::{self, Account, Linker, Next, Refusal, Status};

/// The page of a new account, or of the password of one that exists.
#[derive(Debug, Clone)]
pub(super) struct AccountForm {
    page: adw::NavigationPage,
    /// The server and the address, where they are asked for.
    new: Option<(adw::EntryRow, adw::EntryRow)>,
    password: adw::PasswordEntryRow,
    repeat: Option<adw::PasswordEntryRow>,
    notice: gtk4::Label,
    buttons: Vec<gtk4::Button>,
    working: gtk4::Box,
}

/// The page of the recovery key.
#[derive(Debug, Clone)]
pub(super) struct KeyForm {
    page: adw::NavigationPage,
    key: Arc<MintedSecret>,
    /// Signs in again when writing the key down took long.
    password: Zeroizing<String>,
    typed: adw::EntryRow,
    notice: gtk4::Label,
    submit: gtk4::Button,
    working: gtk4::Box,
}

impl AccountForm {
    fn fields(&self) -> Vec<gtk4::Editable> {
        let mut fields: Vec<gtk4::Editable> = Vec::new();
        if let Some((server, email)) = &self.new {
            fields.extend([server.clone().upcast(), email.clone().upcast()]);
        }
        fields.push(self.password.clone().upcast());
        fields.extend(self.repeat.clone().map(Cast::upcast));
        fields
    }

    /// Something was typed: what was said before is old.
    fn edited(&self) {
        show_notice(&self.notice, None);
        let whole = self.fields().iter().all(|field| !field.text().is_empty());
        self.buttons[0].set_sensitive(whole);
    }

    /// The page stays until the server has answered.
    fn set_working(&self, working: bool) {
        self.working.set_visible(working);
        self.page.set_can_pop(!working);
        for field in self.fields() {
            field.set_sensitive(!working);
        }
        for button in &self.buttons {
            button.set_sensitive(!working);
        }
    }
}

impl KeyForm {
    /// The page stays until the server has answered.
    fn set_working(&self, working: bool) {
        self.working.set_visible(working);
        self.page.set_can_pop(!working);
        self.typed.set_sensitive(!working);
        self.submit.set_sensitive(!working);
    }
}

impl Window {
    /// Link libraries with `linker`, and say on the library's page how far that got.
    pub fn link_with(&self, linker: Option<Linker>) {
        self.imp().linker.replace(linker);
    }

    /// Leave no password and no key behind.
    pub(super) fn forget_link_pages(&self) {
        self.imp().account.take();
        self.imp().key.take();
    }

    /// Do `work` with the open library and the linker, away from the thread that draws. The window
    /// may be closed meanwhile: `work` is cut then.
    async fn link<T: Send + 'static>(
        &self,
        work: impl AsyncFnOnce(&Linker, &mut Workspace) -> Result<T, Refusal> + Send + 'static,
    ) -> Result<T, Refusal> {
        let linker = self.imp().linker.borrow().clone();
        let answer = match (linker, &*self.imp().session.borrow()) {
            (Some(linker), Some(session)) => {
                let (hold, answer) =
                    link::on_session(session, async move |ws| work(&linker, ws).await);
                self.imp().hold.replace(Some(hold));
                answer
            }
            _ => return Err(Refusal::Interrupted),
        };
        // Neither a crash of the library's thread nor its end answers.
        gio::spawn_blocking(move || answer.recv())
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(Err(Refusal::Interrupted))
    }

    /// Say on the library's page where it stands with a server, and offer the next step.
    pub(super) fn show_link_status(&self) {
        if self.imp().linker.borrow().is_none() {
            return;
        }
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let status = window.link(async |linker, ws| Ok(linker.status(ws))).await;
                if let Ok(status) = status {
                    window.draw_link_status(status);
                }
            }
        ));
    }

    fn draw_link_status(&self, status: Status) {
        if let Some(gallery) = &*self.imp().gallery.borrow() {
            // A linked library may still wait to send some, which nothing here can tell yet.
            gallery.tell_only_here(!matches!(status, Status::Linked(_)));
        }
        let Some(body) = self.imp().link.get() else {
            return;
        };
        while let Some(old) = body.first_child() {
            body.remove(&old);
        }
        let strings = self.strings();
        for sentence in strings.link_status(&status) {
            body.append(&paragraph(&sentence));
        }
        let next = match &status {
            Status::Unlinked(_) => strings.get("app.link_library.offer"),
            Status::Unfinished { .. } => strings.get("app.link_library.continue"),
            Status::Linked(_) => return,
        };
        let next = pill(&next);
        next.connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.show_account_page(&status)
        ));
        body.append(&next);
    }

    /// Ask for a new account, or for the password of the one that `status` names.
    fn show_account_page(&self, status: &Status) {
        let strings = self.strings();
        let own = |key: &str| strings.get(&format!("app.link_library.{key}"));
        let body = column();
        let list = boxed_list();
        let password = field(&own("form.password"));
        let notice = notice();
        let working = spinner(&own("working"));
        let mut buttons = Vec::new();

        let (title, new, repeat) = if let Status::Unfinished { account, left } = status {
            body.append(&paragraph(&strings.whose_password(account)));
            if let Some(left) = left {
                body.append(&paragraph(&strings.left(*left)));
            }
            list.append(&password);
            buttons.push(pill(&own("resume.action")));
            // An account with a directory is the library's for good.
            if left.is_some() {
                buttons.push(pill(&own("resume.start_over")));
            }
            (own("resume.title"), None, None)
        } else {
            let name = library::name_of(&self.imp().path.borrow());
            let description = strings.with(
                "app.link_library.form.description",
                &[("name", Value::Str(&name))],
            );
            body.append(&paragraph(&description));
            let entry = |key, purpose| {
                let row = adw::EntryRow::builder()
                    .title(own(key))
                    .input_purpose(purpose)
                    .build();
                name_inside(&row);
                row
            };
            let server = entry("form.server", gtk4::InputPurpose::Url);
            let email = entry("form.email", gtk4::InputPurpose::Email);
            if let Status::Unlinked(Some(tried)) = status {
                server.set_text(&tried.server);
                email.set_text(&tried.email);
            }
            let repeat = field(&own("form.repeat"));
            list.append(&server);
            list.append(&email);
            list.append(&password);
            list.append(&repeat);
            buttons.push(pill(&own("form.action")));
            (own("form.title"), Some((server, email)), Some(repeat))
        };
        body.append(&list);
        body.append(&notice);
        for button in &buttons {
            body.append(button);
        }
        buttons[0].add_css_class("suggested-action");
        buttons[0].set_sensitive(false);
        body.append(&working);

        let form = AccountForm {
            page: page(
                Some(&strings.get("common.back")),
                None,
                &title,
                &narrow(&body),
            ),
            new,
            password,
            repeat,
            notice,
            buttons,
            working,
        };
        self.connect_account(&form);
        let page = form.page.clone();
        self.imp().account.replace(Some(form));
        self.imp().pages.push(&page);
    }

    /// Make the page answer. What its widgets call holds neither the form nor the window.
    fn connect_account(&self, form: &AccountForm) {
        for field in form.fields() {
            field.connect_changed(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_| {
                    if let Some(form) = &*window.imp().account.borrow() {
                        form.edited();
                    }
                }
            ));
        }
        let last = form.repeat.as_ref().unwrap_or(&form.password);
        last.connect_entry_activated(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.submit_account()
        ));
        form.buttons[0].connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.submit_account()
        ));
        if let Some(start_over) = form.buttons.get(1) {
            start_over.connect_clicked(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_| window.start_over()
            ));
        }
        let first = form.fields().remove(0);
        form.page.connect_shown(glib::clone!(
            #[weak]
            first,
            move |_| {
                first.grab_focus();
            }
        ));
    }

    /// Make the account, or go on with it.
    fn submit_account(&self) {
        let Some(form) = self.imp().account.borrow().clone() else {
            return;
        };
        // Also reached by the Enter key, which does not ask whether the button is there to press.
        if !form.buttons[0].is_sensitive() {
            return;
        }
        let password = form.password.passphrase();
        let different = form.repeat.as_ref();
        if let Some(repeat) = different.filter(|repeat| repeat.passphrase() != password) {
            let mismatch = self.strings().get("app.link_library.form.mismatch");
            show_notice(&form.notice, Some(&mismatch));
            repeat.grab_focus();
            return;
        }
        let account = form
            .new
            .as_ref()
            .map(|(server, email)| Account::typed(&server.text(), &email.text()));
        let account = match account.transpose() {
            Ok(account) => account,
            Err(refusal) => {
                show_notice(&form.notice, Some(&self.strings().link_refusal(&refusal)));
                return;
            }
        };
        show_notice(&form.notice, None);
        form.set_working(true);
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let typed = password.clone();
                let next = window
                    .link(async move |linker, ws| match account {
                        Some(account) => linker.start(ws, account, &typed).await,
                        None => linker.resume(ws, &typed).await,
                    })
                    .await;
                form.set_working(false);
                match next {
                    Ok(Next::SaveKey(key)) => window.show_key_page(key, password),
                    Ok(Next::Linked) => window.back_to_library(),
                    Err(Refusal::Interrupted) => {}
                    Err(refusal) => {
                        show_notice(&form.notice, Some(&window.strings().link_refusal(&refusal)));
                        form.password.grab_focus();
                        // The account may exist now.
                        window.show_link_status();
                    }
                }
            }
        ));
    }

    /// Forget the account that was not finished, and ask for another.
    fn start_over(&self) {
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                match window.link(async |linker, ws| linker.forget(ws)).await {
                    Ok(()) => {
                        window.back_to_library();
                        window.show_account_page(&Status::Unlinked(None));
                    }
                    Err(refusal) => {
                        if let Some(form) = &*window.imp().account.borrow() {
                            let why = window.strings().link_refusal(&refusal);
                            show_notice(&form.notice, Some(&why));
                        }
                    }
                }
            }
        ));
    }

    /// Show the library's page alone, with what is true now.
    fn back_to_library(&self) {
        self.forget_link_pages();
        self.imp().pages.pop_to_tag(super::LIBRARY);
        self.show_link_status();
    }

    /// Show `key` for the user to save, and ask for it back.
    fn show_key_page(&self, key: MintedSecret, password: Zeroizing<String>) {
        // The account's page is done: nothing leads back to it.
        self.back_to_library();
        let strings = self.strings();
        let own = |key: &str| strings.get(&format!("app.link_library.{key}"));

        let body = column();
        body.append(&paragraph(&own("key.description")));
        let shown = paragraph(&link::shown(&key));
        shown.set_selectable(true);
        shown.set_wrap_mode(gtk4::pango::WrapMode::Char);
        shown.set_css_classes(&["monospace", "title-4"]);
        body.append(&shown);
        let copy = pill(&own("key.copy"));
        copy.connect_clicked(glib::clone!(
            #[weak]
            shown,
            move |_| shown.clipboard().set_text(&shown.text())
        ));
        body.append(&copy);
        let typed = adw::EntryRow::builder()
            .title(own("key.field"))
            .input_purpose(gtk4::InputPurpose::Password)
            .build();
        name_inside(&typed);
        let list = boxed_list();
        list.append(&typed);
        body.append(&list);
        let notice = notice();
        body.append(&notice);
        let submit = pill(&own("key.action"));
        submit.add_css_class("suggested-action");
        submit.set_sensitive(false);
        body.append(&submit);
        let working = spinner(&own("working"));
        body.append(&working);
        let page = page(
            Some(&strings.get("common.back")),
            None,
            &own("key.title"),
            &narrow(&body),
        );

        typed.connect_changed(glib::clone!(
            #[weak]
            submit,
            #[weak]
            notice,
            move |typed| {
                show_notice(&notice, None);
                submit.set_sensitive(!typed.text().is_empty());
            }
        ));
        typed.connect_entry_activated(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.submit_key()
        ));
        submit.connect_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.submit_key()
        ));
        self.imp().key.replace(Some(KeyForm {
            page: page.clone(),
            key: Arc::new(key),
            password,
            typed,
            notice,
            submit,
            working,
        }));
        self.imp().pages.push(&page);
    }

    /// Store the key, once it was typed back.
    fn submit_key(&self) {
        let Some(form) = self.imp().key.borrow().clone() else {
            return;
        };
        // Also reached by the Enter key, which does not ask whether the button is there to press.
        if !form.submit.is_sensitive() {
            return;
        }
        if !link::is_typed_back(&form.key, &form.typed.text()) {
            let mismatch = self.strings().get("app.link_library.key.mismatch");
            show_notice(&form.notice, Some(&mismatch));
            form.typed.grab_focus();
            return;
        }
        form.set_working(true);
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let (key, password) = (Arc::clone(&form.key), form.password.clone());
                let stored = window
                    .link(async move |linker, ws| linker.finish(ws, &password, &key).await)
                    .await;
                form.set_working(false);
                match stored {
                    Ok(()) => window.back_to_library(),
                    Err(Refusal::Interrupted) => {}
                    // The same key can be tried again.
                    Err(refusal) => {
                        show_notice(&form.notice, Some(&window.strings().link_refusal(&refusal)));
                    }
                }
            }
        ));
    }
}
