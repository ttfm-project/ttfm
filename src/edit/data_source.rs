use super::confirm::ConfirmPrompt;
use super::new_data::Slot;
use super::new_target::PROVISIONAL_NAME;
use super::{editor, hex_text, WriteOptions};
use crate::db::Store;
use crate::itemdata::{
    read_itemdata, without_gz, DataBody, ItemfileType, MAX_ITEMDATA_BYTES,
    TEMP_PREFIX,
};
use crate::query::error::{Warning, WarningSink};
use crate::response::Item;
use crate::types::SType;
use anyhow::{anyhow, bail, Context, Result};
use base64::alphabet;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::engine::{DecodePaddingMode, Engine as _};
use std::ffi::OsStr;
use std::io::{IsTerminal as _, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;
use tempfile::{NamedTempFile, TempDir};

/// Contents that come from outside the query while an edit is prepared.
pub trait DataInput {
    fn stdin(&mut self) -> Result<Box<dyn Read + '_>>;
    fn check_terminal(&self) -> Result<()>;
    /// Returns whether the editor exited successfully.
    fn open_editor(&mut self, command: &str, file: &Path) -> Result<bool>;
}

/// Where the contents of an `itemdata:` edit come from when they are not a
/// text written in the query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataSource {
    Bytes(Arc<[u8]>),
    /// The label holds the path.
    File,
    Stdin,
    TextEditor,
    BinaryEditor,
    /// Contents that `Supply` has read.
    Read(ReadData),
}

const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

pub(super) fn decode(encoding: &str, body: &str) -> Result<Arc<[u8]>> {
    let mut bytes = Vec::new();
    let read = match encoding {
        "base64" => {
            let body: String = body.split_whitespace().collect();
            BASE64.decode_vec(body, &mut bytes).map_err(Into::into)
        }
        "hex" => hex_text::read_digits(body, &mut bytes),
        _ => bail!(
            "unknown encoding '{encoding}' in `itemdata::{encoding}(...)`; \
             use `itemdata::base64(...)` or `itemdata::hex(...)`"
        ),
    };
    read.map_err(|e| {
        anyhow!("invalid {encoding} in `itemdata::{encoding}(...)`: {e}")
    })?;
    Ok(bytes.into())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadData {
    pub file: PathBuf,
    /// Set for contents that continue those of the `Itemfile`.
    pub is_edited: bool,
}

impl DataSource {
    pub fn empty() -> Self {
        Self::Bytes([].into())
    }

    /// Whether the contents have to be read while the edit is prepared.
    pub fn is_pending(&self) -> bool {
        matches!(self, Self::Stdin | Self::TextEditor | Self::BinaryEditor)
    }
}

/// The standard input and the terminal of this process.
pub struct ProcessInput {
    /// `false` where something else, like the interactive mode, reads stdin.
    pub reads_stdin: bool,
}

impl DataInput for ProcessInput {
    fn stdin(&mut self) -> Result<Box<dyn Read + '_>> {
        if !self.reads_stdin {
            bail!("`itemdata:::` cannot read the standard input here");
        }
        Ok(Box::new(std::io::stdin()))
    }

    fn check_terminal(&self) -> Result<()> {
        let is_terminal =
            std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        if !is_terminal {
            bail!(
                "`itemdata:` and `itemdata::` open an editor, \
                 which needs a terminal"
            );
        }
        Ok(())
    }

    fn open_editor(&mut self, command: &str, file: &Path) -> Result<bool> {
        editor::run(command, file)
    }
}

/// What an editor starts from.
pub(super) struct Current {
    body: DataBody,
    filename: String,
    slot: Option<OpenedSlot>,
}

/// An `Itemfile` as it was when its contents were given to an editor.
struct OpenedSlot {
    file: PathBuf,
    state: (SystemTime, u64),
}

impl OpenedSlot {
    fn new(file: &Path) -> Result<Self> {
        Ok(Self {
            file: file.to_path_buf(),
            state: Self::state_of(file)?,
        })
    }

    fn state_of(file: &Path) -> Result<(SystemTime, u64)> {
        let meta = std::fs::metadata(file)
            .with_context(|| format!("cannot read {}", file.display()))?;
        Ok((meta.modified()?, meta.len()))
    }

    fn ensure_untouched(&self) -> Result<()> {
        // A file that is gone counts as changed.
        let is_untouched =
            Self::state_of(&self.file).is_ok_and(|now| now == self.state);
        if !is_untouched {
            bail!(
                "{} was changed or removed while the editor was open",
                self.file.display()
            );
        }
        Ok(())
    }
}

impl Current {
    pub fn blank(filename: &str) -> Self {
        Self {
            body: Vec::new().into(),
            filename: without_gz(filename).to_string(),
            slot: None,
        }
    }

    pub fn of(item: &Item, source: &DataSource) -> Result<Self> {
        let Some(file) = item.get_tag_value(SType::Itemfile.as_str()) else {
            let name = item.get_tag_value(SType::Name.as_str());
            let name = name
                .filter(|n| Path::new(n).file_name() == Some(OsStr::new(n)));
            return Ok(Self::blank(
                name.as_deref().unwrap_or(PROVISIONAL_NAME),
            ));
        };
        let slot = Slot::of(item, PathBuf::from(file));
        let is_binary = slot.itemfile_type == ItemfileType::Binary;
        if is_binary && *source == DataSource::TextEditor {
            bail!(
                "{}: a binary itemfile cannot be opened as a text; \
                 use `itemdata::`",
                item.id
            );
        }
        let opened = OpenedSlot::new(&slot.file)?;
        let filename = slot.logical_filename();
        let is_gztext = slot.itemfile_type == ItemfileType::Gztext;
        let body = match is_binary {
            true => DataBody::File(slot.file),
            false => read_itemdata(&slot.file, is_gztext, MAX_ITEMDATA_BYTES)?
                .into_bytes()
                .into(),
        };
        Ok(Self {
            body,
            filename,
            slot: Some(opened),
        })
    }

    fn ensure_untouched(&self) -> Result<()> {
        self.slot
            .as_ref()
            .map_or(Ok(()), OpenedSlot::ensure_untouched)
    }

    fn copy_to(&self, file: &Path) -> Result<()> {
        let mut out = std::fs::File::create(file)?;
        std::io::copy(&mut self.body.open()?, &mut out)?;
        Ok(())
    }
}

/// Reads the contents that an edit asks for, and keeps the temporary files
/// until the edit is over.
pub(super) struct Supply<'a> {
    input: &'a mut dyn DataInput,
    is_interactive: bool,
    text_editor: Option<String>,
    binary_editor: Option<String>,
    spooled: Option<NamedTempFile>,
    edited: Option<EditedFile>,
}

struct EditedFile {
    dir: TempDir,
    /// The file that was open in the editor.
    file: PathBuf,
}

impl<'a> Supply<'a> {
    pub fn new(options: &WriteOptions, input: &'a mut dyn DataInput) -> Self {
        let is_set = |command: &String| !command.trim().is_empty();
        Self {
            input,
            is_interactive: options.is_interactive(),
            text_editor: options.text_editor.clone(),
            binary_editor: options.binary_editor.clone().filter(is_set),
            spooled: None,
            edited: None,
        }
    }

    /// Tells whether `source` can be read, without reading it.
    pub fn check(&mut self, source: &DataSource) -> Result<()> {
        match source {
            DataSource::Stdin => {
                drop(self.input.stdin()?);
                if self.is_interactive {
                    bail!(
                        "`itemdata:::` takes the standard input, so nothing \
                         can be confirmed; add `-y`, like \
                         `ttfm -y tag <Q> itemdata:::`"
                    );
                }
                Ok(())
            }
            DataSource::TextEditor | DataSource::BinaryEditor => {
                self.input.check_terminal()
            }
            _ => Ok(()),
        }
    }

    /// Reads `source`, with `current` telling what an editor starts from.
    /// `None` means that nothing was changed.
    pub fn read(
        &mut self,
        store: &Store,
        source: &DataSource,
        prompt: &mut dyn ConfirmPrompt,
        current: impl FnOnce() -> Result<Current>,
    ) -> Result<Option<DataSource>> {
        match source {
            DataSource::Stdin => self.read_stdin(store).map(Some),
            source => self.edit(source, &current()?, prompt),
        }
    }

    /// Copies the standard input to a file next to the itemfiles, where it is
    /// going to be stored anyway.
    fn read_stdin(&mut self, store: &Store) -> Result<DataSource> {
        let dir = store.itemfile_dir();
        std::fs::create_dir_all(&dir)?;
        let mut spooled = tempfile::Builder::new()
            .prefix(TEMP_PREFIX)
            .tempfile_in(&dir)?;
        std::io::copy(&mut self.input.stdin()?, &mut spooled)
            .context("failed to read the standard input")?;
        let file = spooled.path().to_path_buf();
        self.spooled = Some(spooled);
        Ok(DataSource::Read(ReadData {
            file,
            is_edited: false,
        }))
    }

    /// Lets the user edit `current`.
    fn edit(
        &mut self,
        source: &DataSource,
        current: &Current,
        prompt: &mut dyn ConfirmPrompt,
    ) -> Result<Option<DataSource>> {
        let dir = tempfile::Builder::new().prefix("ttfm_edit_").tempdir()?;
        let file = dir.path().join(&current.filename);
        if *source == DataSource::BinaryEditor && self.binary_editor.is_none() {
            return self.edit_as_hex(current, dir, file, prompt);
        }
        let command = match (source, &self.binary_editor) {
            (DataSource::BinaryEditor, Some(command)) => command.clone(),
            _ => self.find_text_editor()?,
        };
        current.copy_to(&file)?;
        let is_closed_well = self.input.open_editor(&command, &file)?;
        // An original that cannot be read any more must not cost the edit.
        let is_same = current.body.same_as(&file).unwrap_or(false);
        if !is_same {
            self.keep(dir, file.clone());
        }
        ensure_closed(&command, is_closed_well)?;
        if is_same {
            return Ok(None);
        }
        current.ensure_untouched()?;
        Ok(Some(edited_data(file)))
    }

    fn edit_as_hex(
        &mut self,
        current: &Current,
        dir: TempDir,
        file: PathBuf,
        prompt: &mut dyn ConfirmPrompt,
    ) -> Result<Option<DataSource>> {
        let command = self.find_text_editor()?;
        let mut bytes = Vec::new();
        current.body.open()?.read_to_end(&mut bytes)?;
        let shown = hex_text::dump(&bytes);
        let hex = dir.path().join(format!("{}.hex", current.filename));
        std::fs::write(&hex, &shown)?;
        loop {
            let is_closed_well = self.input.open_editor(&command, &hex)?;
            let text = std::fs::read(&hex)?;
            let edited = hex_text::parse(&String::from_utf8_lossy(&text));
            let is_same = text == shown.as_bytes()
                || edited.as_ref().is_ok_and(|edited| *edited == bytes);
            if is_same {
                ensure_closed(&command, is_closed_well)?;
                return Ok(None);
            }
            if !is_closed_well {
                self.keep(dir, hex);
                ensure_closed(&command, false)?;
                return Ok(None);
            }
            let error = match edited {
                Ok(edited) => {
                    std::fs::write(&file, &edited)?;
                    self.keep(dir, hex);
                    current.ensure_untouched()?;
                    return Ok(Some(edited_data(file)));
                }
                Err(e) => format!("cannot read the hexadecimal text: {e:#}"),
            };
            let reopens = prompt.ask_reopen_editor(&error);
            if !matches!(reopens, Ok(true)) {
                self.keep(dir, hex);
                reopens?;
                bail!(error);
            }
        }
    }

    fn find_text_editor(&self) -> Result<String> {
        editor::text_editor(
            self.text_editor.as_deref(),
            |name| std::env::var(name).ok(),
            editor::is_installed,
        )
    }

    fn keep(&mut self, dir: TempDir, file: PathBuf) {
        self.edited = Some(EditedFile { dir, file });
    }

    /// Leaves the edited file behind unless its contents were stored.
    pub fn finish(self, is_stored: bool, sink: &mut dyn WarningSink) {
        let Some(edited) = self.edited.filter(|_| !is_stored) else {
            return;
        };
        let _ = edited.dir.keep();
        sink.warn(Warning(format!(
            "the edited contents were not stored; they are kept in: {}",
            edited.file.display()
        )));
    }
}

fn edited_data(file: PathBuf) -> DataSource {
    DataSource::Read(ReadData {
        file,
        is_edited: true,
    })
}

fn ensure_closed(command: &str, is_closed_well: bool) -> Result<()> {
    if !is_closed_well {
        bail!("the editor `{command}` failed, so nothing was changed");
    }
    Ok(())
}
