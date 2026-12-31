# Changelog

## 0.4.1 (unreleased)

### Fixed

- All the streams of a compressed dump made of several concatenated streams are
  now read. Previously, only the first stream of dumps compressed with gzip,
  bzip2, XZ or LZ4 was read, and the rest of the history was silently lost.
  As a consequence, dumps compressed with gzip, XZ or LZ4 that are followed by
  data that is not another stream are now rejected, except for the zero padding
  that `gzip` and `xz` accept.
- Dumps that end in the middle of a record are now always reported as such,
  instead of causing a panic in some cases.
- Fix panic or error when a directory that contains branches or tags is copied or
  replaced, and some of those branches or tags, or some of the files and other
  directories in it, are deleted or replaced in the same revision.
- Fix panic when `keep-deleted-tags` is `false` and another branch or tag was
  created from a deleted tag, such as when a tag is renamed, or a deleted tag was
  merged into a branch.
- A merge into a partial branch is now only converted to a Git merge if the
  merged branch has no other changes outside of the subdirectory of the partial
  branch. Otherwise, it is converted to a regular commit. Previously, merging
  the converted partial branch with Git could silently revert those changes.
- Copies of a directory whose `svn:mergeinfo` is the same as in the source are
  no longer considered changes that a merge has to include. Previously, some
  merges from a branch created by such a copy were not converted to Git merges
  when the dump was made with `svnadmin dump`, but they were with
  `svnrdump dump`.

### Other

- MSRV has been bumped to 1.95.

## 0.4.0 (2025-12-23)

### Breaking

- The `delete-files` option now matches file names instead of full paths.

### Added

- Support for partial branches. Partial branches are created by copying a subdirectory
  instead of the root of a branch. This feature is experimental.

### Fixed

- Files and directories named `.svn` and `.git` are now allowed to appear in the
  Subversion repository. Note that those named `.git` will not be included in the
  resulting Git repository.
- Subversion operations that change a file from non-symlink to symlink are now allowed.

### Other

- MSRV has been bumped to 1.85.

## 0.3.0 (2025-06-22)

### Breaking

- Unbranched branch will not be created if `unbranched` is not specified in the
  conversion parameters file.

### Fixed

- Fix incorrectly generated Git deltas for objects larger than 16777215 bytes
  (2^24 - 1).
- Fix panic when merging the creation commit of an unrelated branch.

### Other

- MSRV has been bumped to 1.82.

## 0.2.1 (2024-09-09)

### Changed

- Improved error message on failure to open the Subversion source.

## 0.2.0 (2024-08-10)

### Breaking

- Conversion parameters format is now TOML instead of YAML.

## 0.1.0 (2024-07-22)

- Initial release
