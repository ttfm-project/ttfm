use super::data_source::DataSource;
use super::modify::ResolvedNode;
use crate::itemdata::{
    classify, default_type, recode_for_path, stored_filename, without_gz,
    DataBody, DataWrite, ItemfileType, Recode,
};
use crate::response::Item;
use crate::types::{Label, Origin, SType, TagType};
use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};

/// Contents given by an edit, before the way they are stored is decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewData {
    pub label: Label,
    body: DataBody,
    filename: Option<String>,
    permissions_of: Option<PathBuf>,
    /// Whether they continue the contents of the `Itemfile`.
    is_edited: bool,
}

impl NewData {
    pub fn text(text: String) -> Self {
        Self::bytes(Label::from(text.as_str()), text.into_bytes().into())
    }

    fn bytes(label: Label, body: DataBody) -> Self {
        Self {
            label,
            body,
            filename: None,
            permissions_of: None,
            is_edited: false,
        }
    }

    fn file(file: &Path) -> Result<Self> {
        if !file.is_absolute() {
            bail!("`itemdata:::` needs a full path, but got {file:?}");
        }
        let meta = std::fs::metadata(file)
            .with_context(|| format!("cannot read {}", file.display()))?;
        if meta.is_dir() {
            bail!("{file:?} is a directory; `itemdata:::` reads one file");
        }
        if !meta.is_file() {
            bail!("{file:?} is not a regular file");
        }
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        Ok(Self {
            label: Label::from(format!(":::{}", file.display()).as_str()),
            body: DataBody::File(file.to_path_buf()),
            filename: Some(name.to_string()),
            permissions_of: Some(file.to_path_buf()),
            is_edited: false,
        })
    }

    pub fn of(node: &ResolvedNode) -> Result<Self> {
        let label = || {
            node.label.as_ref().map(Label::as_str).ok_or_else(|| {
                anyhow!("tag type '{}' requires a value", node.tag_type)
            })
        };
        match &node.source {
            None => Ok(Self::text(label()?.to_string())),
            Some(DataSource::File) => Self::file(Path::new(&*label()?)),
            Some(DataSource::Bytes(bytes)) => {
                let label = format!(":: [{} bytes]", bytes.len());
                Ok(Self::bytes(
                    Label::from(label.as_str()),
                    DataBody::Bytes(bytes.clone()),
                ))
            }
            Some(DataSource::Read(read)) => Ok(Self {
                is_edited: read.is_edited,
                ..Self::bytes(
                    Label::from(match read.is_edited {
                        true => "(edited contents)",
                        false => ":::",
                    }),
                    DataBody::File(read.file.clone()),
                )
            }),
            Some(
                DataSource::Stdin
                | DataSource::TextEditor
                | DataSource::BinaryEditor,
            ) => bail!("the contents of 'itemdata:' have not been read"),
        }
    }
}

/// An existing `Itemfile`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    pub file: PathBuf,
    pub itemfile_type: ItemfileType,
    pub has_user_type: bool,
}

impl Slot {
    pub fn of(item: &Item, file: PathBuf) -> Self {
        let itemfile_type =
            itemfile_type_of(item).unwrap_or(ItemfileType::Binary);
        let has_user_tag = item.tags.entries.iter().any(|e| {
            e.origin == Origin::User
                && e.typed_tag.tag_type() == TagType::Base(SType::ItemfileType)
        });
        Self {
            file,
            itemfile_type,
            has_user_type: has_user_tag
                || itemfile_type == ItemfileType::Gztext,
        }
    }

    pub fn filename(&self) -> String {
        let name = self.file.file_name().unwrap_or_default();
        name.to_string_lossy().to_string()
    }

    /// The name of the contents, without the `.gz` of a `gztext`.
    pub fn logical_filename(&self) -> String {
        let name = self.filename();
        match self.itemfile_type {
            ItemfileType::Gztext => without_gz(&name).to_string(),
            _ => name,
        }
    }

    /// The kept type that a copy of this `Itemfile` needs as well.
    pub fn inherited_type(&self) -> UserType {
        match self.has_user_type {
            true => UserType::Set(self.itemfile_type),
            false => UserType::Unchanged,
        }
    }

    /// How the contents leave for a regular file at `to`. A gzip that cannot
    /// be expanded is an error here, before anything is changed.
    pub fn recode_to(&self, to: &Path) -> Result<Recode> {
        let body = DataBody::File(self.file.clone());
        let recode = recode_for_path(&body, self.itemfile_type, to)?;
        if recode == Recode::Expand {
            DataWrite::copy_of(&self.file, recode)
                .check()
                .with_context(|| self.file.display().to_string())?;
        }
        Ok(recode)
    }

    fn current_data(&self) -> NewData {
        NewData::bytes(Label::from(""), DataBody::File(self.file.clone()))
    }
}

pub fn itemfile_type_of(item: &Item) -> Option<ItemfileType> {
    item.get_tag_value(SType::ItemfileType.as_str())?
        .parse()
        .ok()
}

/// What happens to the `itemfile_type:` tag kept in `user_tags`, which holds
/// the types that the contents of a file do not tell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UserType {
    #[default]
    Unchanged,
    Clear,
    Set(ItemfileType),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stored {
    pub filename: String,
    pub write: DataWrite,
    pub itemfile_type: ItemfileType,
    pub user_type: UserType,
}

fn convert(content: ItemfileType, to: ItemfileType) -> Result<Recode> {
    Recode::between(content, to).ok_or_else(|| {
        anyhow!("the contents are not text, so they cannot be stored as {to}")
    })
}

/// Decides how `data` becomes a new `Itemfile` called `name`.
pub fn store_new(
    data: Option<NewData>,
    requested: Option<ItemfileType>,
    name: &str,
) -> Result<Stored> {
    let is_blank = data.is_none();
    let data = data.unwrap_or_else(|| NewData::text(String::new()));
    let content = classify(&data.body)?;
    let to = match requested {
        Some(to) => to,
        None if is_blank => ItemfileType::Text,
        None => default_type(content),
    };
    let name = data.filename.as_deref().unwrap_or(name);
    Ok(Stored {
        filename: match requested.is_none() && is_blank {
            true => name.to_string(),
            false => stored_filename(name, to),
        },
        write: DataWrite {
            recode: convert(content, to)?,
            body: data.body,
            permissions_of: data.permissions_of,
        },
        itemfile_type: to,
        user_type: match to {
            ItemfileType::Text => UserType::Unchanged,
            ItemfileType::Binary if requested.is_none() => UserType::Unchanged,
            to => UserType::Set(to),
        },
    })
}

/// Decides how `slot` is rewritten. Without `data` its contents are kept.
pub fn store_over(
    slot: &Slot,
    data: Option<NewData>,
    requested: Option<ItemfileType>,
) -> Result<Stored> {
    let data = data.unwrap_or_else(|| slot.current_data());
    let content = classify(&data.body)?;
    let kept = Some(slot.itemfile_type).filter(|kept| {
        (content, *kept) == (ItemfileType::Text, ItemfileType::Text)
            || (data.is_edited && Recode::between(content, *kept).is_some())
    });
    let to = requested.or(kept).unwrap_or_else(|| default_type(content));
    let name = data.filename.unwrap_or_else(|| slot.logical_filename());
    // An edited `binary` that has become a text is only told by its tag.
    let is_pinned = requested.is_some()
        || (kept.is_some() && (slot.has_user_type || content != to));
    let wanted = match to {
        ItemfileType::Gztext => UserType::Set(to),
        ItemfileType::Binary if is_pinned => UserType::Set(to),
        _ if slot.has_user_type => UserType::Clear,
        _ => UserType::Unchanged,
    };
    let is_same = slot.has_user_type && slot.itemfile_type == to;
    Ok(Stored {
        filename: stored_filename(&name, to),
        write: DataWrite {
            recode: convert(content, to)?,
            permissions_of: Some(
                data.permissions_of.unwrap_or_else(|| slot.file.clone()),
            ),
            body: data.body,
        },
        itemfile_type: to,
        user_type: match wanted {
            UserType::Set(_) if is_same => UserType::Unchanged,
            wanted => wanted,
        },
    })
}

/// Decides how `slot` is emptied. A `binary` one becomes an empty text.
pub fn emptied(slot: &Slot) -> Stored {
    let (to, recode) = match slot.itemfile_type {
        ItemfileType::Gztext => (ItemfileType::Gztext, Recode::Compress),
        _ => (ItemfileType::Text, Recode::Keep),
    };
    let is_retyped = slot.itemfile_type != to;
    Stored {
        filename: slot.filename(),
        write: DataWrite {
            body: Vec::new().into(),
            recode,
            permissions_of: Some(slot.file.clone()),
        },
        itemfile_type: to,
        user_type: match is_retyped && slot.has_user_type {
            true => UserType::Clear,
            false => UserType::Unchanged,
        },
    }
}

/// The `itemdata:` and `itemfile_type:` values given to one item. More than
/// one of either is ambiguous.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WantedData {
    pub contents: Vec<NewData>,
    pub types: Vec<ItemfileType>,
}

impl WantedData {
    pub fn of(nodes: &[ResolvedNode]) -> Result<Self> {
        let mut wanted = Self::default();
        for n in nodes {
            match n.tag_type {
                TagType::Base(SType::Itemdata) => {
                    push_new(&mut wanted.contents, NewData::of(n)?);
                }
                TagType::Base(SType::ItemfileType) => {
                    let value = n.label.as_ref().map(Label::as_str);
                    let value = value.unwrap_or_default();
                    let itemfile_type = value.parse().map_err(|_| {
                        anyhow!("invalid itemfile_type: {value:?}")
                    })?;
                    push_new(&mut wanted.types, itemfile_type);
                }
                _ => {}
            }
        }
        Ok(wanted)
    }

    pub fn is_empty(&self) -> bool {
        self.contents.is_empty() && self.types.is_empty()
    }

    /// The wanted type that `current` cannot be converted to. New contents
    /// fit any type of `Itemfile`.
    pub fn unreachable_from(
        &self,
        current: ItemfileType,
    ) -> Option<ItemfileType> {
        let is_binary = |t: ItemfileType| t == ItemfileType::Binary;
        self.types.iter().copied().find(|to| {
            self.contents.is_empty() && is_binary(*to) != is_binary(current)
        })
    }
}

fn push_new<T: PartialEq>(values: &mut Vec<T>, value: T) {
    if !values.contains(&value) {
        values.push(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ItemfileType::{Binary, Gztext, Text};
    use UserType::{Clear, Set, Unchanged};

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

    fn data(bytes: &[u8]) -> NewData {
        NewData::bytes(Label::from("x"), bytes.to_vec().into())
    }

    fn edited(bytes: &[u8]) -> NewData {
        NewData {
            is_edited: true,
            ..data(bytes)
        }
    }

    fn gz(text: &str) -> Vec<u8> {
        use std::io::Write as _;
        let mut encoder = flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::default(),
        );
        encoder.write_all(text.as_bytes()).unwrap();
        encoder.finish().unwrap()
    }

    fn slot(
        name: &str,
        itemfile_type: ItemfileType,
        has_user_type: bool,
    ) -> Slot {
        Slot {
            file: PathBuf::from("/villa/itemfile/1").join(name),
            itemfile_type,
            has_user_type,
        }
    }

    fn outcome(s: Stored) -> (String, ItemfileType, Recode, UserType) {
        (s.filename, s.itemfile_type, s.write.recode, s.user_type)
    }

    #[test]
    fn new_contents_choose_their_type_and_name() {
        for (contents, requested, want) in [
            (None, None, ("memo", Text, Recode::Keep, Unchanged)),
            (
                Some(&b"a"[..]),
                None,
                ("memo.gz", Gztext, Recode::Compress, Set(Gztext)),
            ),
            (
                Some(b"a"),
                Some(Text),
                ("memo", Text, Recode::Keep, Unchanged),
            ),
            (
                Some(b"a"),
                Some(Binary),
                ("memo", Binary, Recode::Keep, Set(Binary)),
            ),
            (Some(PNG), None, ("memo", Binary, Recode::Keep, Unchanged)),
            (
                Some(&gz("a")),
                None,
                ("memo.gz", Gztext, Recode::Keep, Set(Gztext)),
            ),
            (
                Some(&gz("a")),
                Some(Text),
                ("memo", Text, Recode::Expand, Unchanged),
            ),
        ] {
            let got = store_new(contents.map(data), requested, "memo");
            let (name, itemfile_type, recode, user_type) = want;
            assert_eq!(
                outcome(got.unwrap()),
                (name.to_string(), itemfile_type, recode, user_type),
                "{contents:?} {requested:?}"
            );
        }
        for to in [Text, Gztext] {
            let err = store_new(Some(data(PNG)), Some(to), "memo");
            assert!(err.unwrap_err().to_string().contains("not text"));
        }
    }

    #[test]
    fn a_type_is_kept_for_an_edited_or_still_plain_text() {
        let text = slot("a.txt", Text, false);
        let gztext = slot("a.txt.gz", Gztext, true);
        let binary = slot("a.bin", Binary, false);
        let pinned = slot("a.bin", Binary, true);
        for (slot, data, want) in [
            (&text, data(b"b"), ("a.txt", Text, Unchanged)),
            (&binary, data(b"b"), ("a.bin.gz", Gztext, Set(Gztext))),
            (&pinned, data(PNG), ("a.bin", Binary, Clear)),
            (&gztext, data(b"b"), ("a.txt.gz", Gztext, Unchanged)),
            (&gztext, data(PNG), ("a.txt", Binary, Clear)),
            (&text, edited(b"b"), ("a.txt", Text, Unchanged)),
            (&text, edited(PNG), ("a.txt", Binary, Unchanged)),
            (&gztext, edited(b"b"), ("a.txt.gz", Gztext, Unchanged)),
            (&gztext, edited(PNG), ("a.txt", Binary, Clear)),
            (&binary, edited(PNG), ("a.bin", Binary, Unchanged)),
            (&binary, edited(b"b"), ("a.bin", Binary, Set(Binary))),
            (&pinned, edited(b"b"), ("a.bin", Binary, Unchanged)),
        ] {
            let case = format!("{slot:?} {data:?}");
            let got = store_over(slot, Some(data), None).unwrap();
            assert_eq!(got.write.permissions_of.as_ref(), Some(&slot.file));
            let (name, itemfile_type, _, user_type) = outcome(got);
            assert_eq!(
                (name.as_str(), itemfile_type, user_type),
                want,
                "{case}"
            );
        }
        let requested = store_over(&text, Some(edited(b"b")), Some(Binary));
        assert_eq!(requested.unwrap().user_type, Set(Binary));
    }

    #[test]
    fn an_emptied_slot_keeps_its_name() {
        for (slot, itemfile_type, recode, user_type) in [
            (slot("a", Text, false), Text, Recode::Keep, Unchanged),
            (
                slot("a.gz", Gztext, true),
                Gztext,
                Recode::Compress,
                Unchanged,
            ),
            (slot("a.png", Binary, false), Text, Recode::Keep, Unchanged),
            (slot("a.png", Binary, true), Text, Recode::Keep, Clear),
        ] {
            assert_eq!(
                outcome(emptied(&slot)),
                (slot.filename(), itemfile_type, recode, user_type)
            );
        }
    }

    #[test]
    fn only_a_type_alone_cannot_cross_binary() {
        let wanted = |contents: &[&[u8]], types: &[ItemfileType]| WantedData {
            contents: contents.iter().map(|c| data(c)).collect(),
            types: types.to_vec(),
        };
        assert_eq!(wanted(&[], &[Gztext]).unreachable_from(Text), None);
        assert_eq!(wanted(&[], &[Text]).unreachable_from(Binary), Some(Text));
        assert_eq!(
            wanted(&[], &[Text, Binary]).unreachable_from(Gztext),
            Some(Binary)
        );
        assert_eq!(wanted(&[b"a"], &[Text]).unreachable_from(Binary), None);
    }
}
