//! What the pool runs on threads of its own, so it never waits behind a sync: browser sign-in,
//! a message's pictures, calendars read from their links, Outlook data files written
//! (`imports.rs` reads them), the check for updates and a new account's servers looked for.

use super::*;

/// Run `f` on a thread of its own, named `name`. When it can't start (the computer out of
/// threads, or a test's [`NO_THREADS`]), the caller answers the job with its failure: nothing is
/// left waiting for an answer that never comes.
pub(in crate::worker) fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    #[cfg(test)]
    if NO_THREADS.with(std::cell::Cell::get) {
        return Err(std::io::Error::other("no thread could be started"));
    }
    std::thread::Builder::new().name(name.into()).spawn(f).map(drop)
}

/// Pictures loaded at the same time.
const PICTURES_AT_ONCE: usize = 6;

/// Up to `n` threads named `name` that share the work sent to them, each taking the next piece
/// as it's done with one, until the sender goes. Fewer when the computer can't start them all;
/// an error when it can't start any.
fn lanes<T: Send + 'static>(name: &str, n: usize, work: impl Fn(T) + Clone + Send + 'static) -> std::io::Result<Sender<T>> {
    let (tx, rx) = mpsc::channel::<T>();
    let rx = Arc::new(Mutex::new(rx));
    for i in 0..n {
        let (rx, work) = (rx.clone(), work.clone());
        let started = spawn(name, move || {
            // The lock is held only while waiting for the next piece, never while working on it.
            while let Some(next) = rx.lock().ok().and_then(|rx| rx.recv().ok()) {
                work(next);
            }
        });
        match started {
            Err(e) if i == 0 => return Err(e),
            Err(_) => break,
            Ok(()) => {}
        }
    }
    Ok(tx)
}

#[cfg(test)]
thread_local! {
    /// On this (test) thread, [`spawn`] starts no thread.
    pub(in crate::worker) static NO_THREADS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl Pool {
    /// Browser sign-in for an OAuth account, on its own thread: the page opens through the UI
    /// (`Event::OpenUrl`), the refresh token goes to the keychain, then the account starts.
    pub(super) fn sign_in(&mut self, account: AccountConfig) {
        let Some(p) = crate::oauth::provider_for_account(&account) else {
            let error = format!("signing in with {} isn't set up in this copy of MailCraft", account.oauth.as_deref().unwrap_or("that provider"));
            return self.sink.emit(Event::Status { account: account.id, status: SyncStatus::NeedsPassword { error } });
        };
        let (sink, creds, id) = (self.sink_of(&account.id), self.creds.clone(), account.id.clone());
        let spawned = spawn("mail-sign-in", move || {
            let mut open = |url: &str| -> std::result::Result<(), String> {
                sink.emit(Event::OpenUrl { url: url.to_string() });
                Ok(())
            };
            match crate::oauth::authorize(&p, &account.email, &mut open, Duration::from_secs(5 * 60)) {
                Ok(t) => match t.refresh {
                    Some(r) => match sink.while_on(|| creds.set(&account, &r)) {
                        // Removed, or moved to Microsoft Graph, which signs in anew.
                        None => log::info!("{}: signed in too late: the account isn't that one any more", account.id),
                        Some(Ok(())) => sink.emit(Event::SignedIn { account: account.id, user: t.user }),
                        Some(Err(e)) => sink.emit(Event::Status {
                            account: account.id,
                            status: SyncStatus::NeedsPassword { error: format!("the sign-in couldn't be kept in the keychain: {e}") },
                        }),
                    },
                    None => sink.emit(Event::Status {
                        account: account.id,
                        status: SyncStatus::NeedsPassword { error: format!("{} gave no lasting sign-in; try again", p.name) },
                    }),
                },
                Err(e) => sink.emit(Event::Status { account: account.id, status: SyncStatus::NeedsPassword { error: e.to_string() } }),
            }
        });
        if let Err(e) = spawned {
            log::warn!("sign-in: {e}");
            let error = format!("the sign-in couldn't begin: {e}");
            self.sink.emit(Event::Status { account: id, status: SyncStatus::NeedsPassword { error } });
        }
    }

    /// Issue #9, online: ask the user in the browser to let an Exchange Online account search its
    /// organisation's directory, a sign-in for those permissions alone; its refresh token is kept
    /// apart from the mail's, which stays as it was whatever the answer.
    pub(super) fn allow_directory(&mut self, account: AccountConfig) {
        let Some(p) = crate::oauth::directory_provider(&account) else {
            let error = "only an Exchange Online account signed in with Microsoft asks for this".to_string();
            return self.sink.emit(Event::DirectoryAllowed { account: account.id, error: Some(error) });
        };
        let (sink, creds, id) = (self.sink_of(&account.id), self.creds.clone(), account.id.clone());
        let spawned = spawn("mail-directory-consent", move || {
            let mut open = |url: &str| -> std::result::Result<(), String> {
                sink.emit(Event::OpenUrl { url: url.to_string() });
                Ok(())
            };
            let error = match crate::oauth::authorize(&p, &account.email, &mut open, Duration::from_secs(5 * 60)) {
                Ok(t) => match t.refresh {
                    Some(r) => sink
                        .while_on(|| creds.set_secret(&account, DIRECTORY_SECRET, &r))
                        .and_then(|kept| kept.err())
                        .map(|e| format!("the permission couldn't be kept in the keychain: {e}")),
                    None => Some(format!("{} gave no lasting permission; try again", p.name)),
                },
                Err(e) => Some(e.to_string()),
            };
            sink.emit(Event::DirectoryAllowed { account: account.id, error });
        });
        if let Err(e) = spawned {
            log::warn!("directory consent: {e}");
            self.sink.emit(Event::DirectoryAllowed { account: id, error: Some(format!("the permission couldn't be asked for: {e}")) });
        }
    }

    /// Load a message's picture, [`PICTURES_AT_ONCE`] at a time: one after another, a server that
    /// hung held up every picture after it, other messages' too.
    pub(super) fn fetch_url(&mut self, url: String) {
        if self.fetcher.is_none() {
            let sink = self.sink.clone();
            let started = lanes("mail-pictures", PICTURES_AT_ONCE, move |url: String| {
                // A message's picture: from the internet only, never this computer's network.
                let (data, error) = match crate::http::get_picture(&url, MAX_PICTURE) {
                    Ok(resp) if resp.ok() => (Some(resp.body), None),
                    Ok(resp) => (None, Some(format!("HTTP {}", resp.status))),
                    Err(e) => (None, Some(e.to_string())),
                };
                sink.emit(Event::Fetched { url, data, error });
            });
            match started {
                Ok(tx) => self.fetcher = Some(tx),
                Err(e) => return self.sink.emit(Event::Fetched { url, data: None, error: Some(e.to_string()) }),
            }
        }
        if let Some(tx) = &self.fetcher {
            let _ = tx.send(url);
        }
    }

    /// Read a calendar subscribed to by its link (issue #7) on a thread of its own: the link the
    /// user gave (their network's too: a calendar server at home), HTTPS never left for HTTP.
    pub(super) fn fetch_calendar(&mut self, account: String, calendar: String, url: String, etag: String, modified: String) {
        let sink = self.sink.clone();
        let (acc, cal) = (account.clone(), calendar.clone());
        let spawned = std::thread::Builder::new().name("mail-calendar".into()).spawn(move || {
            let e = match crate::web_calendar::fetch(&url, &etag, &modified) {
                Ok(crate::web_calendar::Fetched::Unchanged) => {
                    Event::CalendarFetched { account, calendar, ics: None, etag, modified, unchanged: true, error: None }
                }
                Ok(crate::web_calendar::Fetched::Calendar { ics, etag, modified }) => {
                    Event::CalendarFetched { account, calendar, ics: Some(ics), etag, modified, unchanged: false, error: None }
                }
                Err(e) => Event::CalendarFetched {
                    account,
                    calendar,
                    ics: None,
                    etag: String::new(),
                    modified: String::new(),
                    unchanged: false,
                    error: Some(e.to_string()),
                },
            };
            sink.emit(e);
        });
        if let Err(e) = spawned {
            self.sink.emit(Event::CalendarFetched {
                account: acc,
                calendar: cal,
                ics: None,
                etag: String::new(),
                modified: String::new(),
                unchanged: false,
                error: Some(e.to_string()),
            });
        }
    }

    /// Export to a data file on a thread of its own.
    pub(super) fn export_pst(&mut self, account: String, path: String, name: String, follow_up: mailcraft_model::organize::FollowUpDays) {
        // With the changes made just before it.
        self.edits.flush();
        let (sink, store, id) = (self.sink.clone(), self.store.clone(), account.clone());
        let spawned = spawn("mail-export", move || {
            let mut progress = |messages| {
                sink.emit(Event::Exported {
                    account: account.clone(),
                    messages,
                    skipped: 0,
                    already: 0,
                    occurrences: 0,
                    replaced: 0,
                    folders_skipped: 0,
                    done: false,
                    error: None,
                })
            };
            let event = match crate::pst_export::export(&store, &account, &name, std::path::Path::new(&path), &follow_up, &mut progress) {
                Ok(done) => Event::Exported {
                    account,
                    messages: done.messages,
                    skipped: done.skipped,
                    already: done.already,
                    occurrences: done.occurrences,
                    replaced: done.pim_replaced,
                    folders_skipped: done.folders_skipped,
                    done: true,
                    error: None,
                },
                Err(e) => Event::Exported {
                    account,
                    messages: 0,
                    skipped: 0,
                    already: 0,
                    occurrences: 0,
                    replaced: 0,
                    folders_skipped: 0,
                    done: true,
                    error: Some(e),
                },
            };
            sink.emit(event);
        });
        if let Err(e) = spawned {
            self.sink.emit(Event::Exported {
                account: id,
                messages: 0,
                skipped: 0,
                already: 0,
                occurrences: 0,
                replaced: 0,
                folders_skipped: 0,
                done: true,
                error: Some(format!("export: {e}")),
            });
        }
    }

    /// Archive old mail to a data file on a thread of its own.
    pub(super) fn archive_pst(
        &mut self,
        account: String,
        path: String,
        pick: crate::pst_export::Pick,
        follow_up: mailcraft_model::organize::FollowUpDays,
    ) {
        // With the changes made just before it.
        self.edits.flush();
        let (sink, store) = (self.sink.clone(), self.store.clone());
        let failed = |account: String, path: String, error: String| Event::Archived {
            account,
            path,
            messages: 0,
            archived: Vec::new(),
            skipped: 0,
            folders_skipped: 0,
            done: true,
            error: Some(error),
        };
        let (id, file) = (account.clone(), path.clone());
        let spawned = spawn("mail-archive", move || {
            let mut progress = |messages| {
                sink.emit(Event::Archived {
                    account: account.clone(),
                    path: path.clone(),
                    messages,
                    archived: Vec::new(),
                    skipped: 0,
                    folders_skipped: 0,
                    done: false,
                    error: None,
                })
            };
            let event = match crate::pst_export::archive(&store, &account, "Archive", std::path::Path::new(&path), &pick, &follow_up, &mut progress) {
                Ok(done) => Event::Archived {
                    account,
                    path,
                    messages: done.messages,
                    archived: done.archived,
                    skipped: done.skipped,
                    folders_skipped: done.folders_skipped,
                    done: true,
                    error: None,
                },
                Err(e) => failed(account, path, e),
            };
            sink.emit(event);
        });
        if let Err(e) = spawned {
            self.sink.emit(failed(id, file, format!("archive: {e}")));
        }
    }

    /// The releases MailCraft could update to, read on a thread of its own.
    pub(super) fn check_updates(&self) {
        let sink = self.sink.clone();
        let spawned = std::thread::Builder::new().name("mail-updates".into()).spawn(move || {
            let (releases, error) = match crate::updates::releases(&crate::updates::Feed::current()) {
                Ok(r) => (r, None),
                Err(e) => (Vec::new(), Some(e.to_string())),
            };
            sink.emit(Event::Releases { releases, error });
        });
        if let Err(e) = spawned {
            self.sink.emit(Event::Releases { releases: Vec::new(), error: Some(e.to_string()) });
        }
    }

    /// The servers for an address being set up (autoconfiguration), looked for on a thread of
    /// its own.
    pub(super) fn discover(&self, email: String, rules: mailcraft_model::DiscoverRules) {
        let (sink, asked) = (self.sink.clone(), email.clone());
        let spawned = spawn("mail-discover", move || {
            let found = crate::autoconfig::discover_by(&email, &rules);
            let (config, source) = match found {
                Some(f) => (Some(Box::new(f.config)), f.source),
                None => (None, String::new()),
            };
            sink.emit(Event::Discovered { email, config, source });
        });
        if let Err(e) = spawned {
            // Nothing found: the user fills the servers in.
            log::warn!("autoconfiguration: {e}");
            self.sink.emit(Event::Discovered { email: asked, config: None, source: String::new() });
        }
    }

    /// The servers an account's mail service gives where its certificate is for them (issue
    /// #402), looked for on a thread of its own: the account's may be busy failing to connect.
    pub(super) fn find_provider_servers(
        &self,
        account: String,
        email: String,
        host: String,
        names: Vec<String>,
        rules: mailcraft_model::DiscoverRules,
    ) {
        let (sink, asked) = (self.sink.clone(), (account.clone(), host.clone()));
        let spawned = spawn("mail-provider", move || {
            let found = crate::autoconfig::provider_servers(&email, &names, &rules);
            sink.emit(Event::ProviderServers { account, host, imap: found.imap, pop: found.pop, smtp: found.smtp });
        });
        if let Err(e) = spawned {
            log::warn!("the mail service's servers: {e}");
            let (account, host) = asked;
            self.sink.emit(Event::ProviderServers { account, host, imap: None, pop: None, smtp: None });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One picture whose server hangs holds up none of those after it.
    #[test]
    fn a_piece_that_hangs_holds_up_no_other() {
        let (done, finished) = mpsc::channel();
        let (release, hung) = mpsc::channel::<()>();
        let hung = Arc::new(Mutex::new(hung));
        let tx = lanes("test-lanes", 3, move |i: usize| {
            if i == 0 {
                let _ = hung.lock().unwrap().recv_timeout(Duration::from_secs(60));
            }
            let _ = done.send(i);
        })
        .unwrap();
        for i in 0..10 {
            tx.send(i).unwrap();
        }
        let mut others: Vec<usize> = (1..10).map(|_| finished.recv_timeout(Duration::from_secs(20)).unwrap()).collect();
        others.sort_unstable();
        assert_eq!(others, (1..10).collect::<Vec<_>>(), "all but the one that hangs");
        release.send(()).unwrap();
        assert_eq!(finished.recv_timeout(Duration::from_secs(20)).unwrap(), 0);
    }
}
