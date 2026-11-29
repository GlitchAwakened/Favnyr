//! Backend wire types and validation. Unsupported features fail explicitly.

use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};

use zbus::{
    fdo,
    zvariant::{OwnedValue, Value},
};

use super::choices::{self, Choice, WireChoice};
use super::{filters::Filters, selection::native_path};

pub(super) type Options = HashMap<String, OwnedValue>;
pub(super) type Reply = (u32, Options);
pub(super) type Filter = (String, Vec<(u32, String)>);

pub(super) struct ChooserOptions {
    pub(super) parent: super::parent::Parent,
    pub(super) modal: bool,
    pub(super) choices: Vec<Choice>,
    pub(super) save_names: Option<Vec<OsString>>,
    pub(super) save_name: Option<OsString>,
    pub(super) title: String,
    pub(super) accept_label: Option<String>,
    pub(super) directory: bool,
    pub(super) multiple: bool,
    pub(super) folder: Option<PathBuf>,
    pub(super) filters: Vec<Filter>,
    pub(super) matching: Arc<Filters>,
    pub(super) filter_index: usize,
}

fn take<T: TryFrom<OwnedValue>>(options: &mut Options, key: &str) -> fdo::Result<Option<T>> {
    options
        .remove(key)
        .map(|value| {
            T::try_from(value)
                .map_err(|_| fdo::Error::InvalidArgs(format!("Invalid type for {key}")))
        })
        .transpose()
}

impl ChooserOptions {
    pub(super) fn parse_many(
        title: String,
        parent: &str,
        mut options: Options,
    ) -> fdo::Result<Self> {
        if options.len() > 64 {
            return Err(fdo::Error::InvalidArgs("Too many options".into()));
        }
        let files: Vec<Vec<u8>> = take(&mut options, "files")?
            .ok_or_else(|| fdo::Error::InvalidArgs("Missing filenames".into()))?;
        if files.is_empty() || files.len() > 1024 {
            return Err(fdo::Error::InvalidArgs("Invalid filename count".into()));
        }
        let names = files
            .into_iter()
            .map(|mut bytes| {
                if bytes.len() > 4096 || bytes.pop() != Some(0) {
                    return Err(fdo::Error::InvalidArgs("Invalid native filename".into()));
                }
                let name = OsString::from_vec(bytes);
                if !super::save::valid_name(&name) {
                    return Err(fdo::Error::InvalidArgs("Invalid filename component".into()));
                }
                Ok(name)
            })
            .collect::<fdo::Result<Vec<_>>>()?;
        let mut parsed = Self::parse(title, parent, options)?;
        // A filter has nothing to choose from here, since this dialog picks a
        // folder. An option that cannot apply is dropped rather than turned
        // into a refusal, which would deny an application the dialog it gets
        // from every other backend.
        parsed.filters.clear();
        parsed.matching = Arc::new(Filters::default());
        parsed.filter_index = 0;
        parsed.save_names = Some(names);
        parsed.directory = true;
        parsed.multiple = false;
        Ok(parsed)
    }

    pub(super) fn parse_save(
        title: String,
        parent: &str,
        mut options: Options,
    ) -> fdo::Result<Self> {
        if options.len() > 64 {
            return Err(fdo::Error::InvalidArgs("Too many options".into()));
        }
        let name: Option<String> = take(&mut options, "current_name")?;
        if name.as_ref().is_some_and(|name| name.len() > 4096) {
            return Err(fdo::Error::InvalidArgs(
                "Suggested filename is too long".into(),
            ));
        }
        let file = take::<Vec<u8>>(&mut options, "current_file")?
            .map(native_path)
            .transpose()
            .map_err(|e| fdo::Error::InvalidArgs(e.into()))?;
        let mut parsed = Self::parse(title, parent, options)?;
        let name = if let Some(file) = file {
            let name = file
                .file_name()
                .ok_or_else(|| fdo::Error::InvalidArgs("Invalid current file".into()))?
                .to_owned();
            parsed.folder = file.parent().map(ToOwned::to_owned);
            name
        } else {
            OsString::from(name.unwrap_or_default())
        };
        if !name.is_empty() && !super::save::valid_name(&name) {
            return Err(fdo::Error::InvalidArgs("Invalid suggested filename".into()));
        }
        parsed.save_name = Some(name);
        parsed.directory = false;
        parsed.multiple = false;
        Ok(parsed)
    }

    pub(super) fn parse(title: String, parent: &str, mut options: Options) -> fdo::Result<Self> {
        let parent = super::parent::Parent::parse(parent)
            .map_err(|error| fdo::Error::InvalidArgs(error.into()))?;
        if title.len() > 4096 || options.len() > 64 {
            return Err(fdo::Error::InvalidArgs("Request is too large".into()));
        }
        let directory = take(&mut options, "directory")?.unwrap_or(false);
        let multiple = take(&mut options, "multiple")?.unwrap_or(false);
        let modal = take(&mut options, "modal")?.unwrap_or(true);
        let accept_label: Option<String> = take(&mut options, "accept_label")?;
        if accept_label
            .as_ref()
            .is_some_and(|label| label.len() > 1024)
        {
            return Err(fdo::Error::InvalidArgs("Accept label is too long".into()));
        }
        let folder = take::<Vec<u8>>(&mut options, "current_folder")?
            .map(native_path)
            .transpose()
            .map_err(|e| fdo::Error::InvalidArgs(e.into()))?;
        let choices =
            choices::parse(take::<Vec<WireChoice>>(&mut options, "choices")?.unwrap_or_default())?;
        let mut filters: Vec<Filter> = take(&mut options, "filters")?.unwrap_or_default();
        let current: Option<Filter> = take(&mut options, "current_filter")?;
        if filters.is_empty()
            && let Some(filter) = &current
        {
            filters.push(filter.clone());
        }
        let filter_index = current
            .as_ref()
            .and_then(|filter| filters.iter().position(|f| f == filter))
            .unwrap_or(0);
        let matching = Arc::new(
            Filters::parse(&filters).map_err(|error| fdo::Error::InvalidArgs(error.into()))?,
        );
        Ok(Self {
            parent,
            modal,
            choices,
            save_names: None,
            save_name: None,
            title,
            accept_label,
            directory,
            multiple,
            folder,
            filters,
            matching,
            filter_index,
        })
    }

    pub(super) fn result(
        &self,
        uris: Vec<String>,
        filter: usize,
        selected: &[usize],
    ) -> zbus::zvariant::Result<Reply> {
        let mut results = Options::new();
        let invalid = || zbus::zvariant::Error::Message("Invalid choice selection".into());
        if selected.len() != self.choices.len() {
            return Err(invalid());
        }
        if !self.choices.is_empty() {
            let values = self
                .choices
                .iter()
                .zip(selected)
                .map(|(choice, &index)| {
                    Ok((
                        choice.id.clone(),
                        choice.value(index).ok_or_else(invalid)?.to_owned(),
                    ))
                })
                .collect::<zbus::zvariant::Result<Vec<_>>>()?;
            results.insert("choices".into(), Value::from(values).try_to_owned()?);
        }
        results.insert("uris".into(), Value::from(uris).try_to_owned()?);
        if self.save_name.is_none() && self.save_names.is_none() {
            results.insert("writable".into(), false.into());
        }
        if let Some(filter) = self.filters.get(filter) {
            results.insert(
                "current_filter".into(),
                Value::from(filter.clone()).try_to_owned()?,
            );
        }
        Ok((0, results))
    }
}

#[derive(Default)]
struct CompletionState {
    finished: bool,
    reply: Option<Reply>,
    waker: Option<Waker>,
}

/// Close, UI confirmation and disconnect race through one terminal transition.
#[derive(Default)]
pub(super) struct Completion(Mutex<CompletionState>);

impl Completion {
    pub(super) fn finish(&self, reply: Reply) {
        let wake = {
            let mut state = self.0.lock().unwrap();
            if state.finished {
                return;
            }
            state.finished = true;
            state.reply = Some(reply);
            state.waker.take()
        };
        if let Some(waker) = wake {
            waker.wake();
        }
    }

    pub(super) fn cancel(&self) {
        self.finish((1, Options::new()));
    }

    pub(super) fn finished(&self) -> bool {
        self.0.lock().unwrap().finished
    }

    pub(super) fn take_reply(&self) -> Option<Reply> {
        self.0.lock().unwrap().reply.take()
    }

    pub(super) async fn wait(&self) -> Reply {
        std::future::poll_fn(|context| {
            let mut state = self.0.lock().unwrap();
            if let Some(reply) = state.reply.take() {
                return Poll::Ready(reply);
            }
            state.waker = Some(context.waker().clone());
            Poll::Pending
        })
        .await
    }
}
