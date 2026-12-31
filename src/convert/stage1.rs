use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use gix_object::tree::EntryKind;

use super::options::{DirClass, Options};
use super::{ConvertError, git_wrap, meta, svn_tree, tree_builder};
use crate::term_out::ProgressPrint;
use crate::{FHashMap, FHashSet, svn};

pub(super) enum Head {
    Branch(usize),
    Unbranched,
}

pub(super) struct Output {
    pub(super) svn_uuid: Option<uuid::Uuid>,
    pub(super) root_rev_data: Vec<RootCommitData>,
    pub(super) unbranched_rev_data: Vec<UnbranchedRevData>,
    pub(super) branch_data: Vec<BranchData>,
    pub(super) branch_rev_data: Vec<BranchRevData>,
    pub(super) head_branch: Head,
}

pub(super) fn run(
    progress_print: &ProgressPrint,
    options: &Options,
    src_path: &std::path::Path,
    src_is_remote: bool,
    git_import: &mut git_wrap::Importer,
) -> Result<Output, ConvertError> {
    tracing::info!("Stage 1: import SVN repository");

    let mut svn_dump_src = svn::source::DumpSource::open(src_path, src_is_remote).map_err(|e| {
        tracing::error!("failed to open SVN dump source: {e}");
        ConvertError
    })?;

    let svn_dump_reader = svn::dump::DumpReader::new(svn_dump_src.stream()).map_err(|e| {
        tracing::error!("failed to read SVN dump: {e}");
        ConvertError
    })?;

    let r = Stage {
        progress_print,
        options,
        svn_dump_reader,
        git_import,
        svn_uuid: None,
        root_rev_data: Vec::new(),
        svn_rev_map: FHashMap::default(),
        tree_map: FHashMap::default(),
        unbranched_rev_data: Vec::new(),
        branch_data: Vec::new(),
        branch_rev_data: Vec::new(),
        head_branch: None,
        live_branches: FHashMap::default(),
        path_to_branch: FHashMap::default(),
        has_partial_branches: false,
        branch_path_commits: FHashMap::default(),
    }
    .run()?;

    if let Err(e) = svn_dump_src.close() {
        tracing::error!("SVN dump error: {e}");
        return Err(ConvertError);
    }

    Ok(r)
}

#[derive(Clone, Debug)]
struct RootNodeOp {
    path: Vec<u8>,
    action: RootNodeAction,
}

#[derive(Clone, Debug)]
enum RootNodeAction {
    DelFile,
    ModFile,
    DelDir(gix_hash::ObjectId),
    AddDir,
    CopyDir(bool, usize, Vec<u8>),
    ModDir(bool),
}

#[derive(Debug)]
struct BranchOps {
    delete: bool,
    create: Option<BranchCreateOp>,
    modify: bool,
    root_metadata: bool,
    required_in_mergeinfo: bool,
    reset_sub_paths: FHashSet<Vec<u8>>, // TODO: use this
}

#[derive(Debug)]
struct BranchCreateOp {
    is_tag: bool,
    from: Option<(usize, Vec<u8>)>,
}

impl Default for BranchOps {
    fn default() -> Self {
        Self {
            delete: false,
            create: None,
            modify: false,
            root_metadata: false,
            required_in_mergeinfo: false,
            reset_sub_paths: FHashSet::default(),
        }
    }
}

#[derive(Clone, Debug)]
struct UnbranchedNodeOp {
    path: Vec<u8>,
    action: UnbranchedNodeAction,
}

#[derive(Clone, Debug)]
enum UnbranchedNodeAction {
    DelFile,
    ModFile,
    DelDir,
    AddDir,
    CopyDir(bool, usize, Vec<u8>),
    ModDir(bool),
}

struct Stage<'a> {
    progress_print: &'a ProgressPrint,
    options: &'a Options,
    svn_dump_reader: svn::dump::DumpReader<'a>,
    git_import: &'a mut git_wrap::Importer,
    svn_uuid: Option<uuid::Uuid>,
    root_rev_data: Vec<RootCommitData>,
    svn_rev_map: FHashMap<u32, usize>,
    tree_map: FHashMap<gix_hash::ObjectId, Option<gix_hash::ObjectId>>,
    unbranched_rev_data: Vec<UnbranchedRevData>,
    branch_data: Vec<BranchData>,
    branch_rev_data: Vec<BranchRevData>,
    head_branch: Option<Head>,
    live_branches: FHashMap<Vec<u8>, usize>,
    // partial sub-path -> (branch path -> branch id)
    path_to_branch: FHashMap<Vec<u8>, FHashMap<Vec<u8>, Vec<usize>>>,
    has_partial_branches: bool,
    branch_path_commits: FHashMap<Vec<u8>, Vec<(usize, usize)>>,
}

pub(super) struct RootCommitData {
    pub(super) svn_rev: u32,
    pub(super) svn_rev_props: FHashMap<Vec<u8>, Vec<u8>>,
    pub(super) svn_tree_oid: gix_hash::ObjectId,
}

pub(super) struct UnbranchedRevData {
    pub(super) root_rev: usize,
    pub(super) tree_oid: gix_hash::ObjectId,
}

pub(super) struct BranchData {
    pub(super) svn_path: Vec<u8>,
    pub(super) is_tag: bool,
    pub(super) partial_sub_path: Vec<u8>,
    pub(super) deleted: bool,
    pub(super) tip_commit: Option<usize>,
    pub(super) first_root_rev: usize,
    pub(super) last_root_rev: usize,
    /// maps `root_commit <-> branch_commit`
    pub(super) rev_map: Vec<(usize, usize)>,
}

pub(super) struct BranchRevData {
    pub(super) branch: usize,
    pub(super) parent: Option<usize>,
    pub(super) tail: usize,
    pub(super) root_rev: usize,
    pub(super) required_in_mergeinfo: bool,
    pub(super) added_svn_merges: BTreeSet<usize>,
    pub(super) removed_svn_merges: BTreeSet<usize>,
    pub(super) ignore_merges: bool,
    pub(super) fully_reverted_merges_in: BTreeSet<usize>,
    pub(super) tree_oid: gix_hash::ObjectId,
}

#[derive(Debug)]
enum SpecialHandling {
    None,
    Ignore,
    CustomReplace,
}

impl Stage<'_> {
    fn run(mut self) -> Result<Output, ConvertError> {
        self.run_inner()?;

        let head_branch = self.head_branch.ok_or_else(|| {
            tracing::error!(
                "head \"{}\" not found",
                self.options.head_path.escape_ascii(),
            );
            ConvertError
        })?;

        if let Head::Branch(head_branch) = head_branch {
            if self.branch_data[head_branch].is_tag {
                tracing::error!(
                    "head \"{}\" is a tag",
                    self.options.head_path.escape_ascii(),
                );
                return Err(ConvertError);
            }

            if !self.options.keep_deleted_branches && self.branch_data[head_branch].deleted {
                tracing::error!(
                    "head \"{}\" has been removed",
                    self.options.head_path.escape_ascii(),
                );
                return Err(ConvertError);
            }
        }

        Ok(Output {
            svn_uuid: self.svn_uuid,
            root_rev_data: self.root_rev_data,
            unbranched_rev_data: self.unbranched_rev_data,
            branch_data: self.branch_data,
            branch_rev_data: self.branch_rev_data,
            head_branch,
        })
    }

    fn parse_svn_path(&self, path: &[u8]) -> Result<Vec<u8>, ConvertError> {
        if path.is_empty() {
            return Ok(vec![]);
        }

        let mut result = Vec::with_capacity(path.len());
        let backslash = false;
        for (i, component) in path
            .split(|&c| c == b'/' || (backslash && c == b'\\'))
            .enumerate()
        {
            if component.is_empty() || component == b"." || component == b".." {
                tracing::error!(
                    "invalid path component name: \"{}\"",
                    component.escape_ascii(),
                );
                return Err(ConvertError);
            }
            if i != 0 {
                result.push(b'/');
            }
            result.extend(component);
        }
        Ok(result)
    }

    fn file_special_handling(options: &Options, file_name: &[u8]) -> SpecialHandling {
        if file_name == b".git" || options.delete_files.is_match(file_name) {
            SpecialHandling::Ignore
        } else if options.generate_gitignore && file_name == b".gitignore" {
            SpecialHandling::CustomReplace
        } else {
            SpecialHandling::None
        }
    }

    fn ignore_directory(dir_name: &[u8]) -> bool {
        dir_name == b".git"
    }

    fn mod_file_required_in_mergeinfo(&self, path: &[u8]) -> bool {
        !self.options.merge_optional.is_match(path)
    }

    fn get_next_svn_dump_record(&mut self) -> Result<Option<svn::dump::Record>, ConvertError> {
        self.svn_dump_reader.next_record().map_err(|e| {
            tracing::error!("failed to read SVN dump record: {e}");
            ConvertError
        })
    }

    fn run_inner(&mut self) -> Result<(), ConvertError> {
        let mut next_record = self.get_next_svn_dump_record()?;
        while let Some(record) = next_record {
            match record {
                svn::dump::Record::Uuid(uuid) => {
                    if self.svn_uuid.is_some() {
                        tracing::error!("more than one UUID record in SVN dump");
                        return Err(ConvertError);
                    }
                    tracing::info!("SVN repository UUID: {uuid}");
                    self.svn_uuid = Some(uuid);

                    next_record = self.get_next_svn_dump_record()?;
                }
                svn::dump::Record::Rev(rev_record) => {
                    // If the SVN repository is a mirror, pick the UUID of
                    // the original repository, which is present as a property
                    // of revision 0.
                    if let Some(raw_uuid) = rev_record
                        .properties
                        .as_ref()
                        .filter(|_| rev_record.rev_no == 0)
                        .and_then(|props| props.get(b"svn:sync-from-uuid".as_slice()))
                    {
                        let Some(uuid) = std::str::from_utf8(raw_uuid)
                            .ok()
                            .and_then(|raw_uuid| uuid::Uuid::parse_str(raw_uuid).ok())
                        else {
                            tracing::error!(
                                "invalid UUID in svn:sync-from-uuid property: \"{}\"",
                                raw_uuid.escape_ascii()
                            );
                            return Err(ConvertError);
                        };
                        tracing::info!("original SVN repository UUID: {uuid}");
                        self.svn_uuid = Some(uuid);
                    }
                    next_record = self.handle_svn_rev(rev_record)?;
                }
                svn::dump::Record::Node(_) => {
                    tracing::error!("SVN dump has a node record before first revision node");
                    return Err(ConvertError);
                }
            }
        }

        Ok(())
    }

    fn handle_svn_rev(
        &mut self,
        rev_record: svn::dump::RevRecord,
    ) -> Result<Option<svn::dump::Record>, ConvertError> {
        let svn_rev = rev_record.rev_no;

        tracing::debug!("importing SVN revision {svn_rev}");
        self.progress_print
            .set_progress(format!("importing SVN revision {svn_rev}"));
        if self
            .root_rev_data
            .last()
            .is_some_and(|prev| svn_rev <= prev.svn_rev)
        {
            tracing::error!("non monotonic increasing SVN revision numbers");
            return Err(ConvertError);
        }

        let (svn_rev_props, next_record, root_node_ops, root_svn_tree_oid) =
            self.read_svn_rev_tree(rev_record)?;

        self.progress_print.set_progress(format!(
            "importing SVN revision {svn_rev} - splitting branches",
        ));
        let (unbranched_ops, branches_ops) = self.split_branches(&root_node_ops)?;

        let root_commit = self.root_rev_data.len();
        self.svn_rev_map.insert(svn_rev, root_commit);
        self.root_rev_data.push(RootCommitData {
            svn_rev,
            svn_rev_props,
            svn_tree_oid: root_svn_tree_oid,
        });

        if !unbranched_ops.is_empty() {
            self.make_unbranched_tree(svn_rev, &unbranched_ops)?;
        }

        for (i, (branch_path, branch_ops)) in branches_ops.iter().enumerate() {
            self.progress_print.set_progress(format!(
                "importing SVN revision {svn_rev} - preparing branch {} / {}",
                i + 1,
                branches_ops.len(),
            ));
            assert_ne!(branch_path, b"");
            self.make_branch_rev_data(branch_path, branch_ops)?;
        }

        Ok(next_record)
    }

    fn read_svn_rev_tree(
        &mut self,
        rev_record: svn::dump::RevRecord,
    ) -> Result<
        (
            FHashMap<Vec<u8>, Vec<u8>>,
            Option<svn::dump::Record>,
            Vec<RootNodeOp>,
            gix_hash::ObjectId,
        ),
        ConvertError,
    > {
        let mut tree_builder = if let Some(prev_rev_data) = self.root_rev_data.last() {
            tree_builder::TreeBuilder::with_base(prev_rev_data.svn_tree_oid)
        } else {
            let metadata = meta::DirMetadata::default();
            let metadata_oid = self.git_import.put_blob(metadata.serialize(), None)?;
            tree_builder::TreeBuilder::new(metadata_oid)
        };

        let svn_rev = rev_record.rev_no;
        assert!(!self.svn_rev_map.contains_key(&svn_rev));

        let svn_rev_props = rev_record.properties.unwrap_or_default();
        let mut node_ops = Vec::new();

        let mut next_record = None;
        let mut node_no = 0usize;
        while let Some(record) = self.get_next_svn_dump_record()? {
            let svn::dump::Record::Node(mut node_record) = record else {
                next_record = Some(record);
                break;
            };

            node_no += 1;
            self.progress_print.set_progress(format!(
                "importing SVN revision {svn_rev} - svn node {node_no}",
            ));

            let node_path = self.parse_svn_path(&node_record.path)?;
            let node_action = node_record.action;
            let node_kind = node_record.kind;
            let mut copy_from = node_record
                .copy_from
                .as_ref()
                .map(|copy_from| {
                    let rev = *self.svn_rev_map.get(&copy_from.rev).ok_or_else(|| {
                        tracing::error!(
                            "attempted to copy from non-existent SVN rev {}",
                            copy_from.rev
                        );
                        ConvertError
                    })?;
                    let path = self.parse_svn_path(&copy_from.path)?;
                    Ok((rev, path))
                })
                .transpose()?;

            tracing::trace!(
                "SVN dump node record: path=\"{}\", kind={node_kind:?}, action={node_action:?}",
                node_path.escape_ascii(),
            );

            let mut props = node_record.properties.as_ref();

            if node_action == svn::dump::NodeAction::Replace {
                let prev_entry =
                    tree_builder
                        .rm(&node_path, self.git_import)?
                        .ok_or_else(|| {
                            tracing::error!(
                                "attempted to replace non-existent path \"{}\"",
                                node_path.escape_ascii(),
                            );
                            ConvertError
                        })?;
                node_ops.push(RootNodeOp {
                    path: node_path.clone(),
                    action: if let svn_tree::NodeEntry::Dir(rm_tree_oid) = prev_entry {
                        RootNodeAction::DelDir(rm_tree_oid)
                    } else {
                        RootNodeAction::DelFile
                    },
                });
            }

            match node_action {
                svn::dump::NodeAction::Delete => {
                    let prev_entry =
                        tree_builder
                            .rm(&node_path, self.git_import)?
                            .ok_or_else(|| {
                                tracing::error!(
                                    "attempted to delete non-existent path \"{}\"",
                                    node_path.escape_ascii(),
                                );
                                ConvertError
                            })?;
                    node_ops.push(RootNodeOp {
                        path: node_path.clone(),
                        action: if let svn_tree::NodeEntry::Dir(rm_tree_oid) = prev_entry {
                            RootNodeAction::DelDir(rm_tree_oid)
                        } else {
                            RootNodeAction::DelFile
                        },
                    });
                }
                svn::dump::NodeAction::Change
                | svn::dump::NodeAction::Add
                | svn::dump::NodeAction::Replace => match node_kind {
                    None => {
                        tracing::error!("missing Node-kind in SVN dump node record");
                        return Err(ConvertError);
                    }
                    Some(svn::dump::NodeKind::File) => {
                        let mut orig_entry = None;

                        if let Some((copy_from_rev, copy_from_path)) = copy_from.take() {
                            if node_action == svn::dump::NodeAction::Change {
                                tracing::error!("unexpected copy-from in change node");
                                return Err(ConvertError);
                            }

                            let entry = self
                                .svn_tree_ls(
                                    self.root_rev_data[copy_from_rev].svn_tree_oid,
                                    &copy_from_path,
                                )?
                                .ok_or_else(|| {
                                    tracing::error!(
                                        "attempted to copy from non-existent path \"{}\" at rev {}",
                                        copy_from_path.escape_ascii(),
                                        self.root_rev_data[copy_from_rev].svn_rev,
                                    );
                                    ConvertError
                                })?;
                            match entry {
                                svn_tree::NodeEntry::Dir(_) => {
                                    tracing::error!(
                                        "attempted to copy directory as file at \"{}\" in SVN dump",
                                        node_path.escape_ascii(),
                                    );
                                    return Err(ConvertError);
                                }
                                svn_tree::NodeEntry::File {
                                    special,
                                    executable,
                                    oid,
                                } => {
                                    orig_entry = Some((special, executable, oid));
                                }
                            }
                        } else if node_action == svn::dump::NodeAction::Change {
                            let entry = tree_builder
                                .ls_file(&node_path, self.git_import)?
                                .ok_or_else(|| {
                                    tracing::error!(
                                        "attempted to change directory or non-existent path \"{}\"",
                                        node_path.escape_ascii(),
                                    );
                                    ConvertError
                                })?;
                            let svn_tree::NodeEntry::File {
                                special,
                                executable,
                                oid,
                            } = entry
                            else {
                                unreachable!();
                            };
                            orig_entry = Some((special, executable, oid));
                        }

                        let mut props_special = None;
                        let mut props_executable = None;
                        if let Some(props) = props.take() {
                            props_special = props
                                .properties
                                .get(b"svn:special".as_slice())
                                .map(|p| p.is_some())
                                .or_else(|| (!props.is_delta).then_some(false));
                            props_executable = props
                                .properties
                                .get(b"svn:executable".as_slice())
                                .map(|p| p.is_some())
                                .or_else(|| (!props.is_delta).then_some(false));
                        }

                        let new_special = props_special
                            .or_else(|| orig_entry.map(|(special, _, _)| special.is_some()))
                            .unwrap_or(false);
                        let new_executable = props_executable
                            .or(orig_entry.map(|(_, executable, _)| executable))
                            .unwrap_or(false);

                        if let Some(node_text) = node_record.text.take() {
                            let delta_base = orig_entry.map(|(_, _, orig_blob)| orig_blob);

                            let mut svn_text_reader = self.svn_dump_reader.text_reader();
                            let mut obj_writer = self.git_import.put_blob_stream(delta_base);

                            let mut blob_writer: &mut dyn std::io::Write = &mut obj_writer;
                            let mut special_decoder = None;
                            if new_special {
                                special_decoder = Some(SvnSpecialDecoder::new(&mut obj_writer));
                                blob_writer = special_decoder.as_mut().unwrap();
                            }

                            if node_text.is_delta {
                                let mut empty_source: &[u8] = &[];
                                let mut source_reader: &mut dyn std::io::Read = &mut empty_source;
                                let mut obj_reader;
                                let mut special_encoder;
                                if let Some((orig_special, _, orig_oid)) = orig_entry {
                                    obj_reader = Some(self.git_import.get_blob_stream(orig_oid)?);
                                    let obj_reader = obj_reader.as_mut().unwrap();
                                    if let Some(orig_special) = orig_special {
                                        special_encoder =
                                            Some(SvnSpecialEncoder::new(obj_reader, orig_special));
                                        source_reader = special_encoder.as_mut().unwrap();
                                    } else {
                                        source_reader = obj_reader;
                                    }
                                }

                                if let Err(e) = svn::diff::apply(
                                    &mut svn_text_reader,
                                    source_reader,
                                    blob_writer,
                                ) {
                                    tracing::error!("failed to apply SVN delta: {e}");
                                    return Err(ConvertError);
                                };
                            } else {
                                std::io::copy(&mut svn_text_reader, blob_writer).map_err(|e| {
                                    tracing::error!(
                                        "failed to copy SVN node text into Git object: {e}"
                                    );
                                    ConvertError
                                })?;
                            }

                            drop(svn_text_reader);
                            let new_special = if let Some(special_decoder) = special_decoder {
                                Some(special_decoder.finish(&node_path)?)
                            } else {
                                None
                            };
                            let blob_oid = obj_writer.finish()?;

                            tree_builder.mod_blob(
                                &node_path,
                                new_special,
                                new_executable,
                                blob_oid,
                                self.git_import,
                            )?;
                        } else if let Some((orig_special, _, orig_oid)) = orig_entry {
                            let (new_special, oid) = if orig_special.is_none() && new_special {
                                let mut orig_blob_stream =
                                    self.git_import.get_blob_stream(orig_oid)?;
                                let mut new_blob_stream =
                                    self.git_import.put_blob_stream(Some(orig_oid));
                                let mut special_decoder =
                                    SvnSpecialDecoder::new(&mut new_blob_stream);
                                std::io::copy(&mut orig_blob_stream, &mut special_decoder)
                                    .map_err(|e| {
                                        tracing::error!("failed to copy blob data: {e}");
                                        ConvertError
                                    })?;
                                let new_special = special_decoder.finish(&node_path)?;
                                let oid = new_blob_stream.finish()?;
                                (Some(new_special), oid)
                            } else if orig_special.is_some() && !new_special {
                                let mut orig_blob_stream =
                                    self.git_import.get_blob_stream(orig_oid)?;
                                let mut special_encoder = SvnSpecialEncoder::new(
                                    &mut orig_blob_stream,
                                    orig_special.unwrap(),
                                );
                                let mut new_blob_stream =
                                    self.git_import.put_blob_stream(Some(orig_oid));
                                std::io::copy(&mut special_encoder, &mut new_blob_stream).map_err(
                                    |e| {
                                        tracing::error!("failed to copy blob data: {e}");
                                        ConvertError
                                    },
                                )?;
                                let oid = new_blob_stream.finish()?;
                                (None, oid)
                            } else {
                                (orig_special, orig_oid)
                            };
                            tree_builder.mod_entry(
                                &node_path,
                                svn_tree::NodeEntry::File {
                                    special: new_special,
                                    executable: new_executable,
                                    oid,
                                },
                                self.git_import,
                            )?;
                        } else {
                            tracing::error!("missing file content in SVN dump node");
                            return Err(ConvertError);
                        }

                        node_ops.push(RootNodeOp {
                            path: node_path.clone(),
                            action: RootNodeAction::ModFile,
                        });
                    }
                    Some(svn::dump::NodeKind::Dir) => {
                        let mut metadata_oid = None;
                        let props = props.take();
                        if let Some(props) = props {
                            let mut prev_metadata_oid = None;
                            if node_action == svn::dump::NodeAction::Change {
                                let metadata_oid = tree_builder
                                    .ls_metadata(&node_path, self.git_import)?
                                    .ok_or_else(|| {
                                        tracing::error!(
                                            "attempted to change non-existent directory \"{}\"",
                                            node_path.escape_ascii(),
                                        );
                                        ConvertError
                                    })?;
                                prev_metadata_oid = Some(metadata_oid);
                            } else if let Some((copy_from_rev, ref copy_from_path)) = copy_from {
                                let metadata_oid = self
                                    .svn_tree_ls_metadata(
                                        self.root_rev_data[copy_from_rev].svn_tree_oid,
                                        copy_from_path,
                                    )?
                                    .ok_or_else(|| {
                                        tracing::error!(
                                            "attempted to copy from non-existent directory \"{}\" at rev {}",
                                            copy_from_path.escape_ascii(),
                                            self.root_rev_data[copy_from_rev].svn_rev,
                                        );
                                        ConvertError
                                    })?;
                                prev_metadata_oid = Some(metadata_oid);
                            }

                            let mut prev_metadata = None;
                            if let Some(prev_metadata_oid) =
                                prev_metadata_oid.filter(|_| props.is_delta)
                            {
                                let raw_prev_metadata =
                                    self.git_import.get_blob(prev_metadata_oid)?;
                                prev_metadata = Some(
                                    meta::DirMetadata::deserialize(&raw_prev_metadata).map_err(
                                        |_| {
                                            tracing::error!(
                                                "failed to deserialize directory metadata"
                                            );
                                            ConvertError
                                        },
                                    )?,
                                );
                            }

                            let metadata =
                                meta::DirMetadata::from_props(&props.properties, prev_metadata);
                            let new_metadata_oid = self
                                .git_import
                                .put_blob(metadata.serialize(), prev_metadata_oid)?;

                            // Whether the properties of a copied directory are
                            // present in the dump when they are the same as in
                            // the source depends on the tool that made the
                            // dump, so they are only considered when they are
                            // different.
                            if node_action == svn::dump::NodeAction::Change
                                || prev_metadata_oid != Some(new_metadata_oid)
                            {
                                metadata_oid = Some(new_metadata_oid);
                            }
                        } else {
                            // Keep `metadata_oid` as `None`:
                            //  * Preserve metadata from existing or copied directory
                            //  * Use empty metadata for new directory
                        }

                        if node_action == svn::dump::NodeAction::Change {
                            if let Some(metadata_oid) = metadata_oid {
                                tree_builder.mod_metadata(
                                    &node_path,
                                    metadata_oid,
                                    self.git_import,
                                )?;
                            }
                            node_ops.push(RootNodeOp {
                                path: node_path.clone(),
                                action: RootNodeAction::ModDir(metadata_oid.is_some()),
                            });
                        } else if let Some((copy_from_rev, copy_from_path)) = copy_from.take() {
                            let copy_from_entry = self
                                .svn_tree_ls(
                                    self.root_rev_data[copy_from_rev].svn_tree_oid,
                                    &copy_from_path,
                                )?
                                .ok_or_else(|| {
                                    tracing::error!(
                                        "attempted to copy from non-existent directory \"{}\" at rev {}",
                                        copy_from_path.escape_ascii(),
                                        self.root_rev_data[copy_from_rev].svn_rev,
                                    );
                                    ConvertError
                                })?;

                            if !copy_from_entry.is_dir() {
                                tracing::error!(
                                    "\"{}\" at rev {} is expected to be a directory",
                                    copy_from_path.escape_ascii(),
                                    self.root_rev_data[copy_from_rev].svn_rev,
                                );
                                return Err(ConvertError);
                            }
                            tree_builder.mod_entry(&node_path, copy_from_entry, self.git_import)?;
                            if let Some(metadata_oid) = metadata_oid {
                                tree_builder.mod_metadata(
                                    &node_path,
                                    metadata_oid,
                                    self.git_import,
                                )?;
                            }

                            node_ops.push(RootNodeOp {
                                path: node_path.clone(),
                                action: RootNodeAction::CopyDir(
                                    metadata_oid.is_some(),
                                    copy_from_rev,
                                    copy_from_path,
                                ),
                            });
                        } else {
                            let metadata_oid = metadata_oid.map(Ok).unwrap_or_else(|| {
                                let metadata = meta::DirMetadata::default();
                                self.git_import.put_blob(metadata.serialize(), None)
                            })?;
                            tree_builder.mkdir(&node_path, metadata_oid, self.git_import)?;
                            node_ops.push(RootNodeOp {
                                path: node_path.clone(),
                                action: RootNodeAction::AddDir,
                            });
                        }
                    }
                },
            }

            if node_record.text.is_some() {
                tracing::error!("SVN dump node record has unused text content");
                return Err(ConvertError);
            }
            if copy_from.is_some() {
                tracing::error!("SVN dump node record has unused copy-from");
                return Err(ConvertError);
            }
            if props.is_some() {
                tracing::error!("SVN dump node record has unused properties content");
                return Err(ConvertError);
            }
        }

        self.progress_print.set_progress(format!(
            "importing SVN revision {svn_rev} - building svn tree",
        ));

        let svn_tree_oid =
            tree_builder.build(self.git_import, |tree_oid, tree, tree_base, git_import| {
                Self::svn_tree_to_git_tree(
                    self.options,
                    &mut self.tree_map,
                    tree_oid,
                    tree,
                    tree_base,
                    git_import,
                )
            })?;

        Ok((svn_rev_props, next_record, node_ops, svn_tree_oid))
    }

    fn svn_tree_to_git_tree(
        options: &Options,
        tree_map: &mut FHashMap<gix_hash::ObjectId, Option<gix_hash::ObjectId>>,
        svn_tree_oid: gix_hash::ObjectId,
        svn_tree: &svn_tree::Node,
        svn_tree_base: Option<gix_hash::ObjectId>,
        git_import: &mut git_wrap::Importer,
    ) -> Result<(), ConvertError> {
        if tree_map.contains_key(&svn_tree_oid) {
            return Ok(());
        }

        let mut git_tree_entries = Vec::with_capacity(svn_tree.entries.len());

        if options.generate_gitignore {
            let raw_metadata = git_import.get_blob(svn_tree.metadata)?;
            let metadata = meta::DirMetadata::deserialize(&raw_metadata).map_err(|_| {
                tracing::error!("failed to deserialize directory metadata");
                ConvertError
            })?;

            let mut gitignore_data = Vec::<u8>::new();

            let from_svnignore = meta::svnignore_to_gitignore(&metadata.ignore, false);
            if !from_svnignore.is_empty() {
                gitignore_data.extend(b"# ignores from svn:ignore\n");
                gitignore_data.extend(from_svnignore);
            }

            let from_svnglobalignore = meta::svnignore_to_gitignore(&metadata.global_ignores, true);
            if !from_svnglobalignore.is_empty() {
                if !gitignore_data.is_empty() {
                    gitignore_data.push(b'\n');
                }
                gitignore_data.extend(b"# ignores from svn:global-ignores\n");
                gitignore_data.extend(from_svnglobalignore);
            }

            if !gitignore_data.is_empty() {
                let gitignore_oid = git_import.put_blob(gitignore_data, None)?;
                git_tree_entries.push(gix_object::tree::Entry {
                    mode: EntryKind::Blob.into(),
                    filename: b".gitignore".into(),
                    oid: gitignore_oid,
                });
            }
        }

        for (entry_name, svn_tree_entry) in svn_tree.entries.iter() {
            match *svn_tree_entry {
                svn_tree::NodeEntry::Dir(svn_sub_tree_oid) => {
                    if !Self::ignore_directory(entry_name)
                        && let Some(files_sub_tree_oid) = tree_map[&svn_sub_tree_oid]
                    {
                        git_tree_entries.push(gix_object::tree::Entry {
                            mode: EntryKind::Tree.into(),
                            filename: entry_name.clone().into(),
                            oid: files_sub_tree_oid,
                        });
                    }
                }
                svn_tree::NodeEntry::File {
                    special,
                    executable,
                    oid: entry_oid,
                } => match Self::file_special_handling(options, entry_name) {
                    SpecialHandling::None => {
                        git_tree_entries.push(gix_object::tree::Entry {
                            mode: match special {
                                None | Some(svn_tree::FileSpecial::Unknown) => {
                                    if executable {
                                        EntryKind::BlobExecutable.into()
                                    } else {
                                        EntryKind::Blob.into()
                                    }
                                }
                                Some(svn_tree::FileSpecial::Link) => EntryKind::Link.into(),
                            },
                            filename: entry_name.clone().into(),
                            oid: entry_oid,
                        });
                    }
                    SpecialHandling::Ignore => {}
                    SpecialHandling::CustomReplace => {}
                },
            }
        }

        if git_tree_entries.is_empty() {
            tree_map.insert(svn_tree_oid, None);
        } else {
            git_tree_entries.sort_unstable();
            let git_tree_base = svn_tree_base.and_then(|base| tree_map[&base]);
            let git_tree = gix_object::Tree {
                entries: git_tree_entries,
            };
            let git_tree_oid = git_import.put(git_tree, git_tree_base)?;

            tree_map.insert(svn_tree_oid, Some(git_tree_oid));
        }

        Ok(())
    }

    fn split_branches(
        &mut self,
        node_ops: &[RootNodeOp],
    ) -> Result<(Vec<UnbranchedNodeOp>, BTreeMap<Vec<u8>, BranchOps>), ConvertError> {
        let mut pending: VecDeque<_> = node_ops.iter().cloned().collect();

        let mut branches_ops = BTreeMap::<Vec<u8>, BranchOps>::new();
        let mut unbranched_ops = Vec::new();

        while let Some(node_op) = pending.pop_front() {
            match node_op.action {
                RootNodeAction::DelFile => {
                    let dir_path = get_path_base_dir(&node_op.path);
                    match self.options.classify_dir(dir_path) {
                        DirClass::Unbranched | DirClass::BranchParent => {
                            unbranched_ops.push(UnbranchedNodeOp {
                                path: node_op.path,
                                action: UnbranchedNodeAction::DelFile,
                            });
                        }
                        DirClass::Branch(branch_path, _, _) => {
                            let branch_ops = branches_ops.entry(branch_path.to_vec()).or_default();
                            branch_ops.modify = true;
                            branch_ops.required_in_mergeinfo = true;
                        }
                    }
                }
                RootNodeAction::ModFile => {
                    let dir_path = get_path_base_dir(&node_op.path);
                    match self.options.classify_dir(dir_path) {
                        DirClass::Unbranched | DirClass::BranchParent => {
                            unbranched_ops.push(UnbranchedNodeOp {
                                path: node_op.path,
                                action: UnbranchedNodeAction::ModFile,
                            });
                        }
                        DirClass::Branch(branch_path, _, _) => {
                            let branch_ops = branches_ops.entry(branch_path.to_vec()).or_default();
                            branch_ops.modify = true;
                            if !branch_ops.required_in_mergeinfo
                                && self.mod_file_required_in_mergeinfo(&node_op.path)
                            {
                                branch_ops.required_in_mergeinfo = true;
                            }
                        }
                    }
                }
                RootNodeAction::DelDir(tree_oid) => {
                    match self.options.classify_dir(&node_op.path) {
                        DirClass::Unbranched => {
                            unbranched_ops.push(UnbranchedNodeOp {
                                path: node_op.path,
                                action: UnbranchedNodeAction::DelDir,
                            });
                        }
                        DirClass::Branch(branch_path, _, subdir) => {
                            if subdir == b"" {
                                self.delete_branch_in_ops(&mut branches_ops, branch_path);
                            } else {
                                let branch_ops =
                                    branches_ops.entry(branch_path.to_vec()).or_default();
                                branch_ops.modify = true;
                                branch_ops.required_in_mergeinfo = true;
                            }
                        }
                        DirClass::BranchParent => {
                            // The deletion overrides everything done inside the
                            // directory earlier in the revision. `tree_oid` does not
                            // have those changes.
                            let changed_branches: Vec<_> = branches_ops
                                .keys()
                                .filter(|path| is_inside_dir(path, &node_op.path))
                                .cloned()
                                .collect();
                            for branch_path in changed_branches.iter() {
                                self.delete_branch_in_ops(&mut branches_ops, branch_path);
                            }

                            let dir_tree = self.get_svn_tree_node(tree_oid)?;
                            for (entry_name, entry) in dir_tree.entries.iter() {
                                pending.push_front(RootNodeOp {
                                    path: concat_path(&node_op.path, entry_name),
                                    action: if let svn_tree::NodeEntry::Dir(item_hash) = *entry {
                                        RootNodeAction::DelDir(item_hash)
                                    } else {
                                        RootNodeAction::DelFile
                                    },
                                });
                            }

                            unbranched_ops.push(UnbranchedNodeOp {
                                path: node_op.path,
                                action: UnbranchedNodeAction::DelDir,
                            });
                        }
                    }
                }
                RootNodeAction::AddDir => match self.options.classify_dir(&node_op.path) {
                    DirClass::Unbranched | DirClass::BranchParent => {
                        unbranched_ops.push(UnbranchedNodeOp {
                            path: node_op.path,
                            action: UnbranchedNodeAction::AddDir,
                        });
                    }
                    DirClass::Branch(branch_path, is_tag, subdir) => {
                        let branch_ops = branches_ops.entry(branch_path.to_vec()).or_default();
                        if subdir == b"" {
                            branch_ops.create = Some(BranchCreateOp { is_tag, from: None });
                            branch_ops.root_metadata = true;
                        } else {
                            branch_ops.modify = true;
                            branch_ops.reset_sub_paths.insert(subdir.to_vec());
                        }
                        branch_ops.required_in_mergeinfo = true;
                    }
                },
                RootNodeAction::CopyDir(has_metadata, copy_from_rev, copy_from_path) => {
                    match self.options.classify_dir(&node_op.path) {
                        DirClass::Unbranched => {
                            match self.options.classify_dir(&copy_from_path) {
                                DirClass::Branch(copy_from_branch, _, b"") => {
                                    tracing::warn!(
                                        "copying branch \"{}\" to non-branch/tag \"{}\"",
                                        copy_from_branch.escape_ascii(),
                                        node_op.path.escape_ascii(),
                                    );
                                }
                                DirClass::BranchParent => {
                                    tracing::warn!(
                                        "copying branch/tag-container \"{}\" to non-branch/tag-container \"{}\"",
                                        copy_from_path.escape_ascii(),
                                        node_op.path.escape_ascii(),
                                    );
                                }
                                _ => {}
                            }

                            unbranched_ops.push(UnbranchedNodeOp {
                                path: node_op.path,
                                action: UnbranchedNodeAction::CopyDir(
                                    has_metadata,
                                    copy_from_rev,
                                    copy_from_path,
                                ),
                            });
                        }
                        DirClass::Branch(branch_path, is_tag, subdir) => {
                            let branch_ops = branches_ops.entry(branch_path.to_vec()).or_default();
                            if subdir == b"" {
                                branch_ops.create = Some(BranchCreateOp {
                                    is_tag,
                                    from: Some((copy_from_rev, copy_from_path)),
                                });
                                branch_ops.root_metadata = true;
                                branch_ops.required_in_mergeinfo |= has_metadata;
                            } else {
                                branch_ops.modify = true;
                                branch_ops.required_in_mergeinfo = true;
                            }
                        }
                        DirClass::BranchParent => {
                            if let DirClass::Branch(copy_from_branch, _, b"") =
                                self.options.classify_dir(&copy_from_path)
                            {
                                tracing::warn!(
                                    "copying branch \"{}\" to non-branch \"{}\"",
                                    copy_from_branch.escape_ascii(),
                                    node_op.path.escape_ascii(),
                                );
                            }

                            let copy_from_entry = self
                                .svn_tree_ls(
                                    self.root_rev_data[copy_from_rev].svn_tree_oid,
                                    &copy_from_path,
                                )?
                                .ok_or_else(|| {
                                    tracing::error!(
                                        "missing path \"{}\" at rev {}",
                                        copy_from_path.escape_ascii(),
                                        self.root_rev_data[copy_from_rev].svn_rev,
                                    );
                                    ConvertError
                                })?;
                            let svn_tree::NodeEntry::Dir(copy_from_tree_oid) = copy_from_entry
                            else {
                                tracing::error!(
                                    "\"{}\" at rev {} is expected to be a directory",
                                    copy_from_path.escape_ascii(),
                                    self.root_rev_data[copy_from_rev].svn_rev,
                                );
                                return Err(ConvertError);
                            };

                            let dir_tree = self.get_svn_tree_node(copy_from_tree_oid)?;
                            for (entry_name, entry) in dir_tree.entries.iter() {
                                let item_src_path = concat_path(&copy_from_path, entry_name);
                                let item_dst_path = concat_path(&node_op.path, entry_name);

                                if entry.is_dir() {
                                    pending.push_front(RootNodeOp {
                                        path: item_dst_path,
                                        action: RootNodeAction::CopyDir(
                                            has_metadata,
                                            copy_from_rev,
                                            item_src_path,
                                        ),
                                    });
                                } else {
                                    pending.push_front(RootNodeOp {
                                        path: item_dst_path,
                                        action: RootNodeAction::ModFile,
                                    });
                                }
                            }

                            unbranched_ops.push(UnbranchedNodeOp {
                                path: node_op.path,
                                action: UnbranchedNodeAction::AddDir,
                            });
                        }
                    }
                }
                RootNodeAction::ModDir(has_metadata) => {
                    match self.options.classify_dir(&node_op.path) {
                        DirClass::Unbranched => {
                            unbranched_ops.push(UnbranchedNodeOp {
                                path: node_op.path,
                                action: UnbranchedNodeAction::ModDir(has_metadata),
                            });
                        }
                        DirClass::Branch(branch_path, _, subdir) => {
                            let branch_ops = branches_ops.entry(branch_path.to_vec()).or_default();
                            if subdir == b"" {
                                branch_ops.root_metadata |= has_metadata;
                            } else {
                                branch_ops.modify = true;
                            }
                            // a directory change without metadata changes is a no-op.
                            branch_ops.required_in_mergeinfo |= has_metadata;
                        }
                        DirClass::BranchParent => {
                            unbranched_ops.push(UnbranchedNodeOp {
                                path: node_op.path,
                                action: UnbranchedNodeAction::ModDir(has_metadata),
                            });
                        }
                    }
                }
            }
        }

        Ok((net_unbranched_ops(unbranched_ops), branches_ops))
    }

    /// Records the deletion of a branch in the operations of a revision.
    ///
    /// The deletion overrides the previous operations of the revision on the
    /// branch. Nothing is left of a branch created in the same revision.
    fn delete_branch_in_ops(
        &self,
        branches_ops: &mut BTreeMap<Vec<u8>, BranchOps>,
        branch_path: &[u8],
    ) {
        // `live_branches` has the branches at the end of the previous revision.
        if self.live_branches.contains_key(branch_path) {
            branches_ops.insert(
                branch_path.to_vec(),
                BranchOps {
                    delete: true,
                    ..BranchOps::default()
                },
            );
        } else {
            branches_ops.remove(branch_path);
        }
    }

    fn make_unbranched_tree(
        &mut self,
        svn_rev: u32,
        ops: &[UnbranchedNodeOp],
    ) -> Result<(), ConvertError> {
        let mut change_set =
            crate::git::ChangeSet::new(self.unbranched_rev_data.last().map(|r| r.tree_oid));

        let root_rev = self.root_rev_data.len() - 1;

        'op_loop: for (op_no, op) in ops.iter().enumerate() {
            self.progress_print.set_progress(format!(
                "importing SVN revision {svn_rev} - unbranched - node {} / {}",
                op_no + 1,
                ops.len(),
            ));

            let mut components = op.path.split(|&c| c == b'/');
            let entry_name = components.next_back().unwrap();

            for component in components {
                if Self::ignore_directory(component) {
                    continue 'op_loop;
                }
            }

            let mut update_dir_metadata = false;
            match op.action {
                UnbranchedNodeAction::DelFile => {
                    match Self::file_special_handling(self.options, entry_name) {
                        SpecialHandling::None => {
                            change_set.remove(&op.path);
                        }
                        SpecialHandling::Ignore | SpecialHandling::CustomReplace => {}
                    }
                }
                UnbranchedNodeAction::ModFile => {
                    match Self::file_special_handling(self.options, entry_name) {
                        SpecialHandling::None => {
                            let entry = self
                                .svn_tree_ls(self.root_rev_data[root_rev].svn_tree_oid, &op.path)?
                                .ok_or_else(|| {
                                    tracing::error!(
                                        "missing path \"{}\" in meta tree",
                                        op.path.escape_ascii(),
                                    );
                                    ConvertError
                                })?;
                            let (kind, blob) = match entry {
                                svn_tree::NodeEntry::Dir(_) => unreachable!(),
                                svn_tree::NodeEntry::File {
                                    special,
                                    executable,
                                    oid,
                                } => {
                                    let kind = match special {
                                        None | Some(svn_tree::FileSpecial::Unknown) => {
                                            if executable {
                                                EntryKind::BlobExecutable
                                            } else {
                                                EntryKind::Blob
                                            }
                                        }
                                        Some(svn_tree::FileSpecial::Link) => EntryKind::Link,
                                    };
                                    (kind, oid)
                                }
                            };
                            change_set.change(&op.path, kind, blob);
                        }
                        SpecialHandling::Ignore => {}
                        SpecialHandling::CustomReplace => {}
                    }
                }
                UnbranchedNodeAction::DelDir => {
                    if !Self::ignore_directory(entry_name) {
                        change_set.remove(&op.path);
                    }
                }
                UnbranchedNodeAction::AddDir => {
                    if !Self::ignore_directory(entry_name) {
                        update_dir_metadata = true;
                    }
                }
                UnbranchedNodeAction::CopyDir(has_metadata, copy_from_rev, ref copy_from_path) => {
                    if !Self::ignore_directory(entry_name) {
                        if let Some(copy_from_entry) = self.svn_tree_ls(
                            self.root_rev_data[copy_from_rev].svn_tree_oid,
                            copy_from_path,
                        )? {
                            let svn_tree::NodeEntry::Dir(copy_from_oid) = copy_from_entry else {
                                tracing::error!(
                                    "\"{}\" at rev {} is expected to be a directory",
                                    copy_from_path.escape_ascii(),
                                    self.root_rev_data[copy_from_rev].svn_rev,
                                );
                                return Err(ConvertError);
                            };
                            let copy_from_oid = self.tree_map[&copy_from_oid];
                            if let Some(copy_from_oid) = copy_from_oid {
                                change_set.change(&op.path, EntryKind::Tree, copy_from_oid);
                            } else {
                                change_set.remove(&op.path);
                            }
                        }

                        update_dir_metadata = has_metadata;
                    }
                }
                UnbranchedNodeAction::ModDir(has_metadata) => {
                    if !Self::ignore_directory(entry_name) {
                        update_dir_metadata = has_metadata;
                    }
                }
            }

            if update_dir_metadata && self.options.generate_gitignore {
                let Some(svn_tree::NodeEntry::Dir(svn_dir_oid)) =
                    self.svn_tree_ls(self.root_rev_data[root_rev].svn_tree_oid, &op.path)?
                else {
                    tracing::error!("missing directory \"{}\"", op.path.escape_ascii());
                    return Err(ConvertError);
                };
                let git_dir_oid = self.tree_map[&svn_dir_oid];

                let gitignore_path = concat_path(&op.path, b".gitignore");
                if let Some((kind, blob)) = git_dir_oid
                    .and_then(|dir_oid| self.git_import.ls(dir_oid, b".gitignore").transpose())
                    .transpose()?
                {
                    change_set.change(&gitignore_path, kind, blob);
                } else {
                    change_set.remove(&gitignore_path);
                }
            }
        }

        if self.options.head_path.is_empty() {
            self.head_branch = Some(Head::Unbranched);
        }

        let tree_oid = change_set
            .apply(self.git_import.inner())
            .map_err(|e| {
                tracing::error!("failed to apply git change set: {e}");
                ConvertError
            })?
            .unwrap_or_else(|| self.git_import.empty_tree_oid());

        self.unbranched_rev_data
            .push(UnbranchedRevData { root_rev, tree_oid });

        tracing::debug!("committed on unbranched branch");

        Ok(())
    }

    fn make_branch_rev_data(
        &mut self,
        branch_path: &[u8],
        branch_ops: &BranchOps,
    ) -> Result<(), ConvertError> {
        let root_commit = self.root_rev_data.len() - 1;

        if branch_ops.delete {
            if branch_ops.create.is_some() {
                tracing::warn!(
                    "branch/tag \"{}\" is deleted and re-created in the same commit",
                    branch_path.escape_ascii(),
                );
            }

            tracing::debug!("deleting branch/tag \"{}\"", branch_path.escape_ascii());
            let branch = self.live_branches.remove(branch_path).unwrap();
            self.branch_data[branch].deleted = true;
        }

        let mut branch = None;
        if let Some(ref create_op) = branch_ops.create {
            if self.live_branches.contains_key(branch_path) {
                tracing::error!(
                    "branch/tag \"{}\" already exists",
                    branch_path.escape_ascii(),
                );
                return Err(ConvertError);
            } else {
                let mut is_tag = create_op.is_tag;
                let mut tip_commit = None;
                let mut partial_sub_path = Vec::new();
                if let Some((from_rev, ref from_path)) = create_op.from {
                    let mut parent_is_branch = None;
                    if from_path != b""
                        && let DirClass::Branch(parent_branch_path, _, sub_path) =
                            self.options.classify_dir(from_path)
                    {
                        let parent_branch_commits = &self.branch_path_commits[parent_branch_path];
                        let parent_branch_commit = match parent_branch_commits
                            .binary_search_by_key(&from_rev, |&(c, _)| c)
                        {
                            Ok(i) => &parent_branch_commits[i],
                            Err(i) => &parent_branch_commits[i - 1],
                        };
                        let parent_branch_commit = parent_branch_commit.1;
                        let parent_branch =
                            &self.branch_data[self.branch_rev_data[parent_branch_commit].branch];

                        let sub_path = concat_path(&parent_branch.partial_sub_path, sub_path);
                        if sub_path.is_empty()
                            || self.options.check_partial_branch(branch_path, is_tag)
                        {
                            parent_is_branch =
                                Some((parent_branch_commit, parent_branch_path, sub_path));
                        }
                    }

                    if let Some((parent_commit, parent_branch_path, sub_path)) = parent_is_branch {
                        if sub_path.is_empty() {
                            tracing::debug!(
                                "creating branch/tag \"{}\" from \"{}\"",
                                branch_path.escape_ascii(),
                                from_path.escape_ascii(),
                            );
                        } else {
                            tracing::debug!(
                                "creating partial branch/tag \"{}\" from \"{}\" with sub-path \"{}\"",
                                branch_path.escape_ascii(),
                                parent_branch_path.escape_ascii(),
                                sub_path.escape_ascii(),
                            );
                        }
                        partial_sub_path = sub_path.to_vec();
                        tip_commit = Some(parent_commit);
                    } else if is_tag {
                        tracing::warn!(
                            "creating tag \"{}\" from non-branch/tag \"{}\"",
                            branch_path.escape_ascii(),
                            from_path.escape_ascii(),
                        );
                        is_tag = false;
                    } else {
                        tracing::warn!(
                            "creating branch \"{}\" from non-branch/tag \"{}\"",
                            branch_path.escape_ascii(),
                            from_path.escape_ascii(),
                        );
                    }
                } else if is_tag {
                    tracing::warn!(
                        "creating tag \"{}\" with new directory",
                        branch_path.escape_ascii(),
                    );
                    is_tag = false;
                } else {
                    tracing::debug!(
                        "creating branch \"{}\" with new directory",
                        branch_path.escape_ascii(),
                    );
                }

                let new_branch = self.branch_data.len();

                self.branch_data.push(BranchData {
                    svn_path: branch_path.to_vec(),
                    is_tag,
                    partial_sub_path: partial_sub_path.clone(),
                    deleted: false,
                    tip_commit,
                    first_root_rev: root_commit,
                    last_root_rev: root_commit,
                    rev_map: Vec::new(),
                });
                self.live_branches.insert(branch_path.to_vec(), new_branch);
                self.has_partial_branches |= !partial_sub_path.is_empty();
                self.path_to_branch
                    .entry(partial_sub_path)
                    .or_default()
                    .entry(branch_path.to_vec())
                    .or_default()
                    .push(new_branch);

                branch = Some(new_branch);
            }
        } else if !branch_ops.delete {
            tracing::debug!(
                "modification on branch/tag \"{}\"",
                branch_path.escape_ascii(),
            );
            branch = Some(self.live_branches[branch_path]);
        }

        if let Some(branch) = branch {
            let parent_commit = self.branch_data[branch].tip_commit;

            let branch_rev = self.branch_rev_data.len();

            let (added_svn_merges, removed_svn_merges) = if !self.options.enable_merges {
                (BTreeSet::new(), BTreeSet::new())
            } else if let Some(parent_commit) = parent_commit {
                if branch_ops.root_metadata || self.has_partial_branches {
                    self.gather_svn_merges(branch, branch_rev, parent_commit)?
                } else {
                    (BTreeSet::new(), BTreeSet::new())
                }
            } else {
                (BTreeSet::new(), BTreeSet::new())
            };

            let ignore_merges = self
                .options
                .ignore_merges_at
                .get(&self.root_rev_data[root_commit].svn_rev)
                .is_some_and(|ign| ign.contains(branch_path));

            let branch_data = &mut self.branch_data[branch];
            if branch_data.is_tag {
                if branch_ops.create.is_none() {
                    tracing::warn!(
                        "tag \"{}\" has more than one commit",
                        branch_path.escape_ascii(),
                    );
                    branch_data.is_tag = false;
                } else if branch_ops.modify {
                    tracing::warn!(
                        "tag \"{}\" is created with modifications",
                        branch_path.escape_ascii(),
                    );
                    branch_data.is_tag = false;
                }
            }

            branch_data.tip_commit = Some(branch_rev);
            branch_data.last_root_rev = root_commit;
            branch_data.rev_map.push((root_commit, branch_rev));

            let tail_commit = parent_commit.map_or(branch_rev, |p| self.branch_rev_data[p].tail);
            let tree_oid = if let Some(entry) =
                self.svn_tree_ls(self.root_rev_data[root_commit].svn_tree_oid, branch_path)?
            {
                let svn_tree::NodeEntry::Dir(svn_tree_oid) = entry else {
                    tracing::error!("branch root is not a tree");
                    return Err(ConvertError);
                };
                let git_tree_oid = self.tree_map[&svn_tree_oid];

                let branch_data = &mut self.branch_data[branch];
                if branch_data.partial_sub_path.is_empty() {
                    git_tree_oid.unwrap_or_else(|| self.git_import.empty_tree_oid())
                } else {
                    let parent_tree_oid = self.branch_rev_data[parent_commit.unwrap()].tree_oid;
                    let mut change_set = crate::git::ChangeSet::new(Some(parent_tree_oid));
                    if let Some(git_tree_oid) = git_tree_oid {
                        change_set.change(
                            &branch_data.partial_sub_path,
                            EntryKind::Tree,
                            git_tree_oid,
                        );
                    } else {
                        change_set.remove(&branch_data.partial_sub_path);
                    }
                    change_set
                        .apply(self.git_import.inner())
                        .map_err(|e| {
                            tracing::error!("failed to apply git change set: {e}");
                            ConvertError
                        })?
                        .unwrap_or_else(|| self.git_import.empty_tree_oid())
                }
            } else {
                tracing::error!(
                    "missing branch path \"{}\" in svn tree",
                    branch_path.escape_ascii(),
                );
                return Err(ConvertError);
            };

            self.branch_rev_data.push(BranchRevData {
                branch,
                parent: parent_commit,
                tail: tail_commit,
                root_rev: root_commit,
                required_in_mergeinfo: branch_ops.required_in_mergeinfo,
                added_svn_merges,
                removed_svn_merges,
                ignore_merges,
                fully_reverted_merges_in: BTreeSet::new(),
                tree_oid,
            });

            self.branch_path_commits
                .entry(branch_path.to_vec())
                .or_default()
                .push((root_commit, branch_rev));

            if branch_path == self.options.head_path {
                self.head_branch = Some(Head::Branch(branch));
            }
        }

        Ok(())
    }

    fn gather_svn_merges(
        &mut self,
        branch: usize,
        branch_rev: usize,
        branch_tip_commit: usize,
    ) -> Result<(BTreeSet<usize>, BTreeSet<usize>), ConvertError> {
        let mut commit_history = Vec::new();
        let mut history_commit = Some(branch_tip_commit);
        while let Some(some_commit) = history_commit {
            commit_history.push(some_commit);
            history_commit = self.branch_rev_data[some_commit].parent;
        }

        let mut prev_svn_merges = BTreeSet::new();
        for &history_commit in commit_history.iter().rev() {
            for &removed_svn_merge in self.branch_rev_data[history_commit]
                .removed_svn_merges
                .iter()
            {
                prev_svn_merges.remove(&removed_svn_merge);
            }
            prev_svn_merges.extend(&self.branch_rev_data[history_commit].added_svn_merges);
        }

        let mut current_svn_merges = BTreeSet::new();

        let dst_partial_subpath = self.branch_data[branch].partial_sub_path.as_slice();
        for (src_partial_subpath, path_to_branch) in self.path_to_branch.iter() {
            let merge_src_suffix;
            let merge_dst_path;
            match (
                src_partial_subpath.is_empty(),
                dst_partial_subpath.is_empty(),
            ) {
                (true, true) => {
                    merge_src_suffix = b"".as_slice();
                    merge_dst_path = Cow::Borrowed(self.branch_data[branch].svn_path.as_slice());
                }
                (false, true) => {
                    merge_src_suffix = b"".as_slice();
                    merge_dst_path = Cow::Owned(concat_path(
                        &self.branch_data[branch].svn_path,
                        src_partial_subpath,
                    ));
                }
                (true, false) => {
                    merge_src_suffix = dst_partial_subpath;
                    merge_dst_path = Cow::Borrowed(self.branch_data[branch].svn_path.as_slice());
                }
                (false, false) => {
                    // Get common prefix length
                    let common_len = src_partial_subpath
                        .iter()
                        .zip(dst_partial_subpath.iter())
                        .take_while(|&(a, b)| a == b)
                        .count();
                    if common_len == src_partial_subpath.len()
                        && common_len == dst_partial_subpath.len()
                    {
                        merge_src_suffix = b"".as_slice();
                        merge_dst_path =
                            Cow::Borrowed(self.branch_data[branch].svn_path.as_slice());
                    } else if common_len == src_partial_subpath.len()
                        && dst_partial_subpath[common_len] == b'/'
                    {
                        merge_src_suffix = &dst_partial_subpath[(common_len + 1)..];
                        merge_dst_path =
                            Cow::Borrowed(self.branch_data[branch].svn_path.as_slice());
                    } else if common_len == dst_partial_subpath.len()
                        && src_partial_subpath[common_len] == b'/'
                    {
                        merge_src_suffix = b"".as_slice();
                        merge_dst_path = Cow::Owned(concat_path(
                            &self.branch_data[branch].svn_path,
                            &src_partial_subpath[(common_len + 1)..],
                        ));
                    } else {
                        // Disjoint partial branches
                        continue;
                    }
                }
            }

            let Some(metadata) = self.try_get_dir_metadata(
                self.root_rev_data.last().unwrap().svn_tree_oid,
                &merge_dst_path,
            )?
            else {
                continue;
            };
            let svn_mergeinfo =
                meta::parse_mergeinfo(&metadata.mergeinfo, &metadata.svnmerge_integrated);

            for (merged_svn_path, merged_svn_revs) in svn_mergeinfo.iter() {
                let unsuffixed_merged_svn_path = if merge_src_suffix.is_empty() {
                    merged_svn_path.as_slice()
                } else if let Some(unsuffixed) = merged_svn_path
                    .strip_suffix(merge_src_suffix)
                    .and_then(|s| s.strip_suffix(b"/"))
                {
                    unsuffixed
                } else {
                    // merge from non-branch
                    continue;
                };
                let Some(branch_list) = path_to_branch
                    .get(unsuffixed_merged_svn_path)
                    .map(Vec::as_slice)
                else {
                    // merge from non-branch
                    continue;
                };

                for &merged_branch in branch_list.iter() {
                    if merged_branch == branch {
                        // skip merges from itself
                        continue;
                    }

                    let branch_first_root_rev = self.branch_data[merged_branch].first_root_rev;
                    let branch_last_root_rev = self.branch_data[merged_branch].last_root_rev;

                    let branch_first_svn_rev = self.root_rev_data[branch_first_root_rev].svn_rev;
                    let branch_last_svn_rev = self.root_rev_data[branch_last_root_rev].svn_rev;

                    for &(mut start_svn_rev, mut end_svn_rev, non_inheritable) in
                        merged_svn_revs.iter()
                    {
                        if non_inheritable {
                            continue;
                        }

                        if start_svn_rev > branch_last_svn_rev || end_svn_rev < branch_first_svn_rev
                        {
                            // range does not include any commit made in this branch
                            continue;
                        }

                        start_svn_rev = start_svn_rev.max(branch_first_svn_rev);
                        end_svn_rev = end_svn_rev.min(branch_last_svn_rev);

                        let start_root_rev = loop {
                            if let Some(&r) = self.svn_rev_map.get(&start_svn_rev) {
                                break r;
                            } else {
                                // At some point it will reach `branch_last_svn_rev`
                                start_svn_rev += 1;
                            }
                        };

                        let end_root_rev = loop {
                            if let Some(&r) = self.svn_rev_map.get(&end_svn_rev) {
                                break r;
                            } else {
                                // At some point it will reach `branch_first_svn_rev`
                                end_svn_rev -= 1;
                            }
                        };

                        if start_root_rev > branch_last_root_rev
                            || end_root_rev < branch_first_root_rev
                        {
                            // range does not include any commit made in this branch
                            continue;
                        }

                        let start_merged_root_rev = branch_first_root_rev.max(start_root_rev);
                        let end_merged_root_rev = branch_last_root_rev.min(end_root_rev);
                        for merged_root_rev in start_merged_root_rev..=end_merged_root_rev {
                            if let Ok(i) = self.branch_data[merged_branch]
                                .rev_map
                                .binary_search_by_key(&merged_root_rev, |&(c, _)| c)
                            {
                                current_svn_merges
                                    .insert(self.branch_data[merged_branch].rev_map[i].1);
                            }
                        }
                    }
                }
            }
        }

        let added_svn_merges: BTreeSet<usize> = current_svn_merges
            .difference(&prev_svn_merges)
            .copied()
            .collect();

        let removed_svn_merges: BTreeSet<usize> = prev_svn_merges
            .difference(&current_svn_merges)
            .copied()
            .collect();
        if !removed_svn_merges.is_empty() {
            tracing::debug!("reverted {} SVN merge(s)", removed_svn_merges.len());

            let mut history_commit = Some(branch_tip_commit);
            while let Some(some_commit) = history_commit {
                if !self.branch_rev_data[some_commit]
                    .added_svn_merges
                    .is_empty()
                {
                    if removed_svn_merges
                        .is_superset(&self.branch_rev_data[some_commit].added_svn_merges)
                    {
                        tracing::debug!(
                            "fully reverted merge made in \"{}\"@{}",
                            self.branch_data[self.branch_rev_data[some_commit].branch]
                                .svn_path
                                .escape_ascii(),
                            self.root_rev_data[self.branch_rev_data[some_commit].root_rev].svn_rev,
                        );
                        self.branch_rev_data[some_commit]
                            .fully_reverted_merges_in
                            .insert(branch_rev);
                    } else if removed_svn_merges
                        .is_subset(&self.branch_rev_data[some_commit].added_svn_merges)
                    {
                        tracing::debug!(
                            "partially reverted merge made in \"{}\"@{}",
                            self.branch_data[self.branch_rev_data[some_commit].branch]
                                .svn_path
                                .escape_ascii(),
                            self.root_rev_data[self.branch_rev_data[some_commit].root_rev].svn_rev,
                        );
                    }
                }
                history_commit = self.branch_rev_data[some_commit].parent;
            }
        }

        Ok((added_svn_merges, removed_svn_merges))
    }

    fn get_svn_tree_node(&self, oid: gix_hash::ObjectId) -> Result<svn_tree::Node, ConvertError> {
        let raw = self.git_import.get_blob(oid)?;
        svn_tree::Node::deserialize(&raw).map_err(|_| {
            tracing::error!("failed to parse tree {oid}");
            ConvertError
        })
    }

    fn svn_tree_ls(
        &self,
        root_tree_oid: gix_hash::ObjectId,
        path: &[u8],
    ) -> Result<Option<svn_tree::NodeEntry>, ConvertError> {
        if path.is_empty() {
            return Ok(Some(svn_tree::NodeEntry::Dir(root_tree_oid)));
        }

        let mut cur_entry = svn_tree::NodeEntry::Dir(root_tree_oid);
        for entry_name in path.split(|&c| c == b'/') {
            let svn_tree::NodeEntry::Dir(cur_tree_oid) = cur_entry else {
                return Ok(None);
            };

            let raw_cur_tree = self.git_import.get_blob(cur_tree_oid)?;
            let entry = svn_tree::Node::deserialize_find_entry(&raw_cur_tree, entry_name).map_err(
                |_| {
                    tracing::error!("failed to parse tree {cur_tree_oid}");
                    ConvertError
                },
            )?;
            if let Some(entry) = entry {
                cur_entry = entry;
            } else {
                return Ok(None);
            }
        }

        Ok(Some(cur_entry))
    }

    fn svn_tree_ls_metadata(
        &self,
        root_tree_oid: gix_hash::ObjectId,
        path: &[u8],
    ) -> Result<Option<gix_hash::ObjectId>, ConvertError> {
        let Some(svn_tree::NodeEntry::Dir(tree_oid)) = self.svn_tree_ls(root_tree_oid, path)?
        else {
            return Ok(None);
        };
        let raw_tree = self.git_import.get_blob(tree_oid)?;
        svn_tree::Node::deserialize_only_metadata(&raw_tree)
            .map_err(|_| {
                tracing::error!("failed to parse tree {tree_oid}");
                ConvertError
            })
            .map(Some)
    }

    /// Returns `Ok(None)` if the directory does not exist.
    fn try_get_dir_metadata(
        &self,
        root_tree_oid: gix_hash::ObjectId,
        dir_path: &[u8],
    ) -> Result<Option<meta::DirMetadata>, ConvertError> {
        let Some(metadata_oid) = self.svn_tree_ls_metadata(root_tree_oid, dir_path)? else {
            return Ok(None);
        };

        let raw_metadata = self.git_import.get_blob(metadata_oid)?;
        meta::DirMetadata::deserialize(&raw_metadata)
            .map_err(|_| {
                tracing::error!("failed to deserialize directory metadata");
                ConvertError
            })
            .map(Some)
    }
}

struct SvnSpecialDecoder<T: std::io::Write> {
    sink: T,
    state: SvnSpecialDecoderState,
}

enum SvnSpecialDecoderState {
    Head { buf: [u8; 5], len: usize },
    Data(svn_tree::FileSpecial),
}

impl<T: std::io::Write> SvnSpecialDecoder<T> {
    fn new(sink: T) -> Self {
        Self {
            sink,
            state: SvnSpecialDecoderState::Head {
                buf: [0; 5],
                len: 0,
            },
        }
    }

    fn finish(mut self, node_path: &[u8]) -> Result<svn_tree::FileSpecial, ConvertError> {
        let special = match self.state {
            SvnSpecialDecoderState::Head { buf, len } => {
                assert!(len < buf.len());
                self.sink.write_all(&buf[..len]).map_err(|e| {
                    tracing::error!("failed to write blob data: {e}");
                    ConvertError
                })?;
                svn_tree::FileSpecial::Unknown
            }
            SvnSpecialDecoderState::Data(special) => special,
        };
        if special == svn_tree::FileSpecial::Unknown {
            tracing::warn!(
                "unknown \"svn:special\" file kind at \"{}\" in SVN dump",
                node_path.escape_ascii(),
            );
        }
        Ok(special)
    }
}

impl<T: std::io::Write> std::io::Write for SvnSpecialDecoder<T> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self.state {
            SvnSpecialDecoderState::Head {
                buf: ref mut head_buf,
                ref mut len,
            } => {
                assert!(*len < head_buf.len());

                let len_to_copy = buf.len().min(head_buf.len() - *len);
                head_buf[*len..][..len_to_copy].copy_from_slice(&buf[..len_to_copy]);
                *len += len_to_copy;

                let buf_full = *len == head_buf.len();
                let head_buf = &head_buf[..*len];
                if head_buf.starts_with(b"link ") {
                    self.sink.write_all(&head_buf[5..])?;
                    self.state = SvnSpecialDecoderState::Data(svn_tree::FileSpecial::Link);
                } else if buf_full {
                    self.sink.write_all(head_buf)?;
                    self.state = SvnSpecialDecoderState::Data(svn_tree::FileSpecial::Unknown);
                }

                Ok(len_to_copy)
            }
            SvnSpecialDecoderState::Data(_) => self.sink.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self.state {
            SvnSpecialDecoderState::Head { .. } => Ok(()),
            SvnSpecialDecoderState::Data(_) => self.sink.flush(),
        }
    }
}

struct SvnSpecialEncoder<T: std::io::Read> {
    source: T,
    state: SvnSpecialEncoderState,
}

enum SvnSpecialEncoderState {
    LinkHead(usize),
    Data,
}

impl<T: std::io::Read> SvnSpecialEncoder<T> {
    fn new(source: T, special: svn_tree::FileSpecial) -> Self {
        Self {
            source,
            state: match special {
                svn_tree::FileSpecial::Unknown => SvnSpecialEncoderState::Data,
                svn_tree::FileSpecial::Link => SvnSpecialEncoderState::LinkHead(0),
            },
        }
    }
}

impl<T: std::io::Read> std::io::Read for SvnSpecialEncoder<T> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.state {
            SvnSpecialEncoderState::LinkHead(ref mut pos) => {
                let head = b"link ";
                assert!(*pos < head.len());
                let rem_head = &head[*pos..];
                let len_to_copy = rem_head.len().min(buf.len());
                buf[..len_to_copy].copy_from_slice(&rem_head[..len_to_copy]);
                *pos += len_to_copy;
                if *pos == head.len() {
                    self.state = SvnSpecialEncoderState::Data;
                }
                Ok(len_to_copy)
            }
            SvnSpecialEncoderState::Data => self.source.read(buf),
        }
    }
}

pub(crate) fn concat_path(a: &[u8], b: &[u8]) -> Vec<u8> {
    assert!(!a.ends_with(b"/"));
    assert!(!a.starts_with(b"/"));
    assert!(!b.ends_with(b"/"));
    assert!(!b.starts_with(b"/"));

    if a.is_empty() {
        b.to_vec()
    } else if b.is_empty() {
        a.to_vec()
    } else {
        let mut r = Vec::with_capacity(a.len() + 1 + b.len());
        r.extend(a);
        r.push(b'/');
        r.extend(b);
        r
    }
}

/// Removes the operations overridden by a later deletion.
///
/// The remaining operations that add or modify something refer to paths that
/// exist at the end of the revision. Deletions are kept, since they can be
/// needed to remove what was there in the previous revision.
fn net_unbranched_ops(ops: Vec<UnbranchedNodeOp>) -> Vec<UnbranchedNodeOp> {
    let mut deleted_paths = FHashSet::default();
    let mut net_ops = Vec::with_capacity(ops.len());
    for op in ops.into_iter().rev() {
        match op.action {
            UnbranchedNodeAction::DelFile | UnbranchedNodeAction::DelDir => {
                deleted_paths.insert(op.path.clone());
                net_ops.push(op);
            }
            UnbranchedNodeAction::ModFile
            | UnbranchedNodeAction::AddDir
            | UnbranchedNodeAction::CopyDir(..)
            | UnbranchedNodeAction::ModDir(_) => {
                let mut path = op.path.as_slice();
                while !path.is_empty() && !deleted_paths.contains(path) {
                    path = get_path_base_dir(path);
                }
                if path.is_empty() {
                    net_ops.push(op);
                }
            }
        }
    }
    net_ops.reverse();
    net_ops
}

fn is_inside_dir(path: &[u8], dir_path: &[u8]) -> bool {
    path.strip_prefix(dir_path)
        .is_some_and(|rem| rem.starts_with(b"/"))
}

fn get_path_base_dir(path: &[u8]) -> &[u8] {
    if let Some(sep_pos) = path.iter().rposition(|&c| c == b'/') {
        &path[..sep_pos]
    } else {
        b""
    }
}
