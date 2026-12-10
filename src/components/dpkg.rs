use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read};
use std::str::FromStr;
use std::sync::LazyLock;

use anyhow::{Context, Result};
use camino::{Utf8Path, Utf8PathBuf};
use cap_std_ext::cap_std::{
    fs::{Dir, File},
    time::SystemClock,
};
use chrono::{DateTime, format::ParseErrorKind};
use flate2::read::GzDecoder;
use indexmap::IndexMap;
use openssl::hash::{Hasher, MessageDigest};
use regex::Regex;

use crate::{
    components::{ComponentId, ComponentInfo, ComponentsRepo, FileMap},
    utils::{Canonicalizer, calculate_stability},
};

const REPO_NAME: &str = "dpkg";

/// Path to the dpkg database directory
const DPKG_DB_PATH: &str = "var/lib/dpkg";

/// Path to the package status database
const DPKG_STATUS_PATH: &str = "var/lib/dpkg/status";

/// Path to the diversions database
const DPKG_DIVERSIONS_PATH: &str = "var/lib/dpkg/diversions";

/// Path to package file lists
const DPKG_INFO_PATH: &str = "var/lib/dpkg/info";

/// Path where package-specific changelogs are kept
const DPKG_CHANGELOG_PATH: &str = "usr/share/doc";

// Standard Debian control fields used by this repository
const DPKG_FIELD_PKG_NAME: &str = "Package";
const DPKG_FIELD_PKG_ARCH: &str = "Architecture";
const DPKG_FIELD_PKG_SOURCE: &str = "Source";
const DPKG_FIELD_PKG_STATUS: &str = "Status";
const DPKG_FIELD_PKG_CONFFILES: &str = "Conffiles";

/// File extension for package file listings
const DPKG_INFO_LIST_EXT: &str = "list";

/// File extension for package file checksums
const DPKG_INFO_CHECKSUMS_EXT: &str = "md5sums";

/// Priority-sorted list of possible filenames for Debian-formatted package changelogs.
///
/// Rationale for the given priority is as follows:
/// - `changelog.Debian.gz`: If this exists, this is always the package maintainer's changelog, and
///   should detail every change (and, importantly, the change's timestamp) published for that
///   particular package.
/// - `changelog.gz`: For "non-native" packages, this is usually the upstream changelog; however,
///   for software maintained by the Debian project itself (e.g. `apt`, `dpkg`), this file is used
///   instead of `changelog.Debian.gz`. Some non-native packages may also use this for their Debian
///   packaging changelog in legacy scenarios.
/// - `NEWS.gz`: Per the Debian policy manual, this _can_ be used as both the Debian package
///   changelog and the upstream changelog if the maintainer for both the upstream software and the
///   Debian package are the same, although this is uncommon.
///
/// There is often a `NEWS.Debian.gz` file that can be found alongside these other changelog files,
/// but it is not included here as its intent is to be a Debian-formatted changelog only consisting
/// of curated, noteworthy changes, and may not capture the full history of updates for a
/// particular package.
///
/// References:
/// - [Debian Policy Manual - 12.7 Changelog files and release notes](https://www.debian.org/doc/debian-policy/ch-docs.html#changelog-files-and-release-notes)
/// - [Debian Policy Manual - 4.4 Debian changelog: `debian/changelog`](https://www.debian.org/doc/debian-policy/ch-source.html#debian-changelog-debian-changelog)
/// - [Debian Developer Reference - 6.3.5 Supplementing changelogs with `NEWS.Debian` files](https://www.debian.org/doc/manuals/developers-reference/best-pkging-practices.html#supplementing-changelogs-with-news-debian-files)
const DPKG_CHANGELOG_FILENAMES: &[&str] = &["changelog.Debian.gz", "changelog.gz", "NEWS.gz"];

/// MD5 checksum of an empty/null file
const EMPTY_FILE_MD5SUM: &str = "d41d8cd98f00b204e9800998ecf8427e";

/// Matching pattern for the standard-compliant prefix of a Debian changelog header
static CHANGELOG_FOOTER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ --.+>  (.+)$").unwrap());

/// ComponentsRepo implementation for dpkg/deb-based systems.
///
/// Uses the dpkg database to determine file ownership and groups files by their "Source" field
/// (if present).
pub struct DpkgRepo {
    /// Unique component (Source) names mapped to builddate and stability, indexed by ComponentId.
    components: IndexMap<String, (u64, f64)>,

    /// Mapping from installed file path to list of ComponentId
    ///
    /// It's common for directories to be owned by more than one component (i.e.
    /// from _different_ packages).
    path_to_components: HashMap<Utf8PathBuf, Vec<ComponentId>>,

    /// MD5 digest index for files orphaned from dpkg (path in /var/lib/dpkg/info/* but not on
    /// rootfs). Maps hex digest to ComponentId.
    orphan_digest_index: HashMap<String, ComponentId>,
}

/// Indicates the target of an installed file diversion, and what package (if any) is responsible
/// for the diversion.
#[derive(Debug, Default, PartialEq, Eq)]
struct DpkgFileDiversion {
    /// The path to where the file was diverted
    to: Utf8PathBuf,

    /// The package that applied the diversion, or `None` if the diversion was local/manual
    owner: Option<String>,
}

/// Helper Iterator for parsing control files.
struct DebControlIterator<I>(I);

/// Debian package configuration state.
///
/// See https://sources.debian.org/src/dpkg/1.23.7/lib/dpkg/dpkg-db.h#L178-L187
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum DebStatus {
    #[default]
    NotInstalled,
    ConfigFiles,
    HalfInstalled,
    Unpacked,
    HalfConfigured,
    TriggersAwaited,
    TriggersPending,
    Installed,
}

/// Relevant metadata for a Debian package.
#[derive(Debug, Default)]
struct DebMetadata {
    /// Name of the package.
    name: String,

    /// The package's architecture, or None if the architecture is "all"
    architecture: Option<String>,

    /// The name of the source package, or None if the package name is the same as its source
    /// package
    source: Option<String>,

    /// The configuration state of the package. This is the third part of the "Status" field.
    status: DebStatus,
}

/// Represents a Debian package's installation state.
#[derive(Debug, Default)]
struct DebPackage {
    /// The package's control metadata
    metadata: DebMetadata,

    /// The set of configuration files installed/managed by the package
    conffiles: HashMap<Utf8PathBuf, String>,
}

impl DpkgRepo {
    /// Load the dpkg database from the given rootfs. The `files` parameter is used to canonicalize
    /// paths from dpkg file listings.
    ///
    /// Returns `Ok(None)` if no dpkg database is detected.
    pub fn load(rootfs: &Dir, files: &super::FileMap, now: u64) -> Result<Option<Self>> {
        if !has_dpkg_db(rootfs)? {
            return Ok(None);
        }

        let mut canonicalizer = Canonicalizer::new(rootfs, files);

        let diversions = if rootfs.is_file(DPKG_DIVERSIONS_PATH) {
            read_diversions(rootfs.open(DPKG_DIVERSIONS_PATH)?)?
        } else {
            HashMap::new()
        };

        let pkgs = Self::read_status(rootfs.open(DPKG_STATUS_PATH)?, &mut canonicalizer)?;
        Self::load_from_pkgs(pkgs, diversions, &mut canonicalizer, now).map(|repo| Some(repo))
    }

    /// Reads the contents of the dpkg status file (essentially just a concatenation of the control
    /// files of every installed package, with some additional fields) into a package listing.
    fn read_status(
        status_file: impl Read,
        canonicalizer: &mut Canonicalizer<'_>,
    ) -> Result<Vec<DebPackage>> {
        DebControlIterator(BufReader::new(status_file).lines())
            .map(|res| {
                res.map(|stanza| DebPackage::from_control(stanza, canonicalizer))
                    .flatten()
            })
            .collect()
    }

    /// Builds the component repository from a list of installed packages by reading the file lists
    /// for each package and computing a component stability score for that component based on its
    /// changelog.
    ///
    /// This also builds metadata for establishing weak claims by storing mappings of known file
    /// hashes and configuration file paths to component IDs.
    fn load_from_pkgs(
        pkgs: Vec<DebPackage>,
        diversions: HashMap<Utf8PathBuf, DpkgFileDiversion>,
        canonicalizer: &mut Canonicalizer<'_>,
        now: u64,
    ) -> Result<Self> {
        let mut components: IndexMap<String, (u64, f64)> = IndexMap::new();
        let mut path_to_components: HashMap<Utf8PathBuf, Vec<ComponentId>> = HashMap::new();
        let mut orphan_digest_to_components: HashMap<String, Vec<ComponentId>> = HashMap::new();

        let rootfs = canonicalizer.get_root();
        for pkg in pkgs {
            let component_name = pkg.component_name();
            let entry = components.entry(component_name.to_string());
            let component_id = ComponentId(entry.index());

            let (file_list, changelog_times) = if pkg.has_installed_files() {
                (
                    pkg.get_file_list(&diversions, canonicalizer)?,
                    pkg.changelog_timestamps(rootfs)?,
                )
            } else {
                (Vec::new(), Vec::new())
            };

            let build_time = determine_build_timestamp(rootfs, &file_list)?
                .unwrap_or(changelog_times.iter().next().map(|t| *t).unwrap_or(now));
            let stability = calculate_stability(&changelog_times, build_time, now);

            // Build out the component stability map
            match entry {
                indexmap::map::Entry::Occupied(mut e) => {
                    // Build times across subpackages for a given source can vary.
                    // We want the max() of all of them as the clamp.
                    let (existing_bt, existing_stability) = e.get_mut();
                    *existing_bt = (*existing_bt).max(build_time);

                    if stability != *existing_stability && !changelog_times.is_empty() {
                        // Package stability is derived primarily from the changelog, although
                        // it falls back on build timestamps if no changelog is available. If a
                        // previously calculated stability for the component differs from the
                        // computed stability for another package in the same component, this can
                        // indicate a version mismatch between packages. This results in suboptimal
                        // packing and is a likely indicator in the image construction.
                        //
                        // However, if the components' packages lack a changelog, it is possible
                        // that we may see a different stability due to variations in the build
                        // time. Simply warn so the user is aware.
                        tracing::warn!(
                            package = %pkg.name(),
                            "Package changelog differs from sibling with same source"
                        );
                    }

                    // clamp to the minimum stability
                    *existing_stability = (*existing_stability).min(stability);
                    tracing::trace!(
                        component = %component_name,
                        buildtime = %existing_bt,
                        stability = %existing_stability,
                        "Multiple DEB packages from same source component"
                    );
                }
                indexmap::map::Entry::Vacant(e) => {
                    tracing::trace!(component = %component_name, id=component_id.0, "deb component created");
                    e.insert((build_time, stability));
                }
            }

            // Collect hashes of orphaned files
            let orphan_hashes = pkg.get_orphan_hashes(
                canonicalizer.get_root(),
                canonicalizer.get_file_map(),
                &diversions,
            )?;
            for hash in orphan_hashes.into_iter() {
                orphan_digest_to_components
                    .entry(hash)
                    .or_default()
                    .push(component_id);
            }

            // Collect installed file paths
            for path in file_list.into_iter() {
                path_to_components
                    .entry(path)
                    .or_default()
                    .push(component_id);
            }

            // Collect configuration file paths
            for (path, checksum) in pkg.conffiles.into_iter() {
                // only associate a config file with a package if its contents are exactly as
                // shipped by the package
                if rootfs.is_file(path.strip_prefix("/").unwrap_or(path.as_ref()))
                    && compute_md5(canonicalizer.get_root(), &path)? == checksum
                {
                    path_to_components
                        .entry(path)
                        .or_default()
                        .push(component_id);
                } else {
                    // mark the conffile's original checksum as orphaned in case it was moved
                    // elsewhere
                    orphan_digest_to_components
                        .entry(checksum)
                        .or_default()
                        .push(component_id);
                }
            }
        }

        // Prune ambiguous entries from the orphan index
        let total_orphans = orphan_digest_to_components.len();
        let orphan_digest_index: HashMap<String, ComponentId> = orphan_digest_to_components
            .into_iter()
            .filter_map(|(digest, ids)| {
                let unique_ids: HashSet<ComponentId> = ids.into_iter().collect();
                if unique_ids.len() > 1 {
                    tracing::trace!(
                        digest = %digest,
                        components = unique_ids.len(),
                        "excluding ambiguous orphan digest"
                    );
                    None
                } else {
                    unique_ids.into_iter().next().map(move |id| (digest, id))
                }
            })
            .collect();

        tracing::debug!(
            index_size = orphan_digest_index.len(),
            ambiguous_excluded = total_orphans - orphan_digest_index.len(),
            "built orphan digest index"
        );

        Ok(Self {
            components,
            path_to_components,
            orphan_digest_index,
        })
    }
}

impl DebPackage {
    /// Reads the state of an installed Debian package from the given control paragraph
    fn from_control(
        stanza: HashMap<String, String>,
        canonicalizer: &mut Canonicalizer<'_>,
    ) -> Result<Self> {
        // diverted conffiles are specifically not supported by dpkg,
        // see end of https://www.debian.org/doc/debian-policy/ap-pkg-diversions.html
        let conffiles = stanza
            .get(DPKG_FIELD_PKG_CONFFILES)
            .unwrap_or(&String::new())
            .lines()
            .filter_map(|conffile| conffile.split_once(" ")) // ignore conffiles without checksums
            .map(|(path_str, checksum)| {
                canonicalize_file_path(Utf8Path::new(&path_str), canonicalizer)
                    .map(|path| (path, checksum.to_owned()))
            })
            .collect::<Result<HashMap<Utf8PathBuf, String>>>()?;

        let metadata = DebMetadata::try_from(stanza)?;

        Ok(Self {
            metadata,
            conffiles,
        })
    }

    /// Convenience method to read the package name.
    fn name(&self) -> &str {
        self.metadata.name.as_str()
    }

    /// Convenience method to read the package status.
    fn status(&self) -> DebStatus {
        self.metadata.status
    }

    fn architecture(&self) -> Option<&str> {
        self.metadata
            .architecture
            .as_ref()
            .map(|arch| arch.as_str())
    }

    /// Convenience method for determining the component the package belongs to.
    ///
    /// If present, this will use the Source field in the package's control file, and will fall
    /// back to the package name if this field is not present.
    fn component_name(&self) -> &str {
        if let Some(source) = self.metadata.source.as_ref() {
            source.as_str()
        } else {
            self.metadata.name.as_str()
        }
    }

    /// Determines if the package owns files installed on the filesystem, based on the package's
    /// installation state in the dpkg database.
    fn has_installed_files(&self) -> bool {
        self.status() != DebStatus::ConfigFiles && self.status() != DebStatus::NotInstalled
    }

    /// Returns a file handle to the requested package info file, if it exists.
    fn get_pkg_info(&self, rootfs: &Dir, info_file: &str) -> Result<Option<File>> {
        let pkg_info_dir = Utf8Path::new(DPKG_INFO_PATH);

        if let Some(arch) = self.architecture() {
            let pkg_info_filepath =
                pkg_info_dir.join(format!("{}:{}.{}", self.name(), arch, info_file));

            if rootfs.is_file(&pkg_info_filepath) {
                return rootfs
                    .open(pkg_info_filepath)
                    .map(|f| Some(f))
                    .map_err(anyhow::Error::from);
            }
        }

        let pkg_info_filepath = pkg_info_dir.join(format!("{}.{}", self.name(), info_file));

        if rootfs.is_file(&pkg_info_filepath) {
            rootfs
                .open(pkg_info_filepath)
                .map(|f| Some(f))
                .map_err(anyhow::Error::from)
        } else {
            Ok(None)
        }
    }

    /// Reads the list of installed file paths for this package, accounting for any diversions.
    /// File paths are not canonicalized, and are exactly as reported by the package's .list file.
    fn get_file_list(
        &self,
        diversions: &HashMap<Utf8PathBuf, DpkgFileDiversion>,
        canonicalizer: &mut Canonicalizer<'_>,
    ) -> Result<Vec<Utf8PathBuf>> {
        if let Some(pkg_file_list) =
            self.get_pkg_info(canonicalizer.get_root(), DPKG_INFO_LIST_EXT)?
        {
            // exclude conffiles for the file listing, they are handled by a separate mechanism
            read_file_list(pkg_file_list)?
                .into_iter()
                .filter(|path| !self.conffiles.contains_key(path.as_path()))
                .map(|path| {
                    canonicalize_file_path(
                        resolve_diversion(&path, diversions, self.name()),
                        canonicalizer,
                    )
                })
                .collect()
        } else {
            if self.has_installed_files() {
                // if we have reason to believe installed files exist, print a warning
                tracing::warn!(
                    package = self.name(),
                    "Could not find file list for package, ignoring"
                );
            }
            Ok(Vec::new())
        }
    }

    /// Returns a list of UNIX timestamps for every entry in the package's changelog file, sorted
    /// in reverse chronological order.
    ///
    /// If no Debian-format changelog could be found, this returns `Ok(Vec::new())`.
    fn changelog_timestamps(&self, rootfs: &Dir) -> Result<Vec<u64>> {
        let pkg_dir = Utf8Path::new(DPKG_CHANGELOG_PATH).join(self.name());

        if !rootfs.is_dir(&pkg_dir) {
            tracing::warn!(
                package = self.name(),
                "Package documentation directory does not exist",
            );
            return Ok(Vec::new());
        }

        for changelog_filename in DPKG_CHANGELOG_FILENAMES {
            let changelog_path = pkg_dir.join(changelog_filename);

            if !rootfs.is_file(&changelog_path) {
                continue;
            }

            match read_changelog_timestamps(GzDecoder::new(rootfs.open(&changelog_path)?))
                .with_context(|| format!("Reading changelog file '{}'", changelog_path))
            {
                Ok(timestamps) => {
                    if !timestamps.is_empty() {
                        return Ok(timestamps);
                    }
                }
                Err(e) => return Err(e),
            }
        }

        tracing::warn!(package = self.name(), "Could not find changelog");
        Ok(Vec::new())
    }

    /// Returns a list of file hashes associated with this package that do not correspond to a known
    /// (non-empty) file on the rootfs. Returns an empty list if no checksum listing could be
    /// found.
    ///
    /// This method does not handle orphaned conffiles, which may occur if a package's distributed
    /// configuration file is renamed to preserve an original copy while allowing for a customized
    /// version to be kept in the canonical location.
    fn get_orphan_hashes(
        &self,
        rootfs: &Dir,
        files: &FileMap,
        diversions: &HashMap<Utf8PathBuf, DpkgFileDiversion>,
    ) -> Result<Vec<String>> {
        self.get_pkg_info(rootfs, DPKG_INFO_CHECKSUMS_EXT)?
            .map(|md5sums_file| {
                BufReader::new(md5sums_file)
                    .lines()
                    .filter_map(|line| match line {
                        Ok(line) => match line.split_once("  ") {
                            Some((sum, path)) => {
                                // make the path absolute if it is not
                                let mut path: Cow<'_, Utf8Path> = Cow::from(Utf8Path::new(path));
                                if !path.is_absolute() {
                                    path = Cow::Owned(Utf8Path::new("/").join(path));
                                }

                                // resolve any diversions in the path
                                let path =
                                    resolve_diversion(path.as_ref(), diversions, self.name());

                                if files.contains_key(path) {
                                    // exclude paths that exist on the rootfs (not orphaned)
                                    None
                                } else if sum == EMPTY_FILE_MD5SUM {
                                    // exclude empty files (determined by comparing the hash with the hash
                                    // of an empty file)
                                    None
                                } else {
                                    Some(Ok(sum.to_string()))
                                }
                            }
                            None => {
                                // don't blow up the rechunker just because one line is formatted
                                // improperly
                                tracing::warn!(
                                    package = self.name(),
                                    "Invalid md5sum line for package: {}",
                                    line
                                );
                                None
                            }
                        },
                        Err(e) => Some(Err(anyhow::Error::from(e))),
                    })
            })
            .into_iter()
            .flatten()
            .collect()
    }
}

impl ComponentsRepo for DpkgRepo {
    fn name(&self) -> &'static str {
        REPO_NAME
    }

    fn default_priority(&self) -> usize {
        10
    }

    fn strong_claims_for_path(
        &self,
        path: &Utf8Path,
        _file_info: &super::FileInfo,
    ) -> Vec<ComponentId> {
        // Don't claim dpkg database paths -- let them fall into chunkah/unclaimed
        if let Ok(rel_path) = path.strip_prefix("/")
            && rel_path.starts_with(DPKG_DB_PATH)
        {
            return Vec::new();
        }

        self.path_to_components
            .get(path)
            .map(|entries| entries.clone())
            .unwrap_or_default()
    }

    fn weak_claims_for_path(
        &self,
        rootfs: &Dir,
        path: &Utf8Path,
        file_info: &super::FileInfo,
    ) -> Result<Vec<ComponentId>> {
        // We can only match by digest if
        // a) there are digests to match against, and
        // b) the path is a regular file
        if self.orphan_digest_index.is_empty() || file_info.file_type != super::FileType::File {
            return Ok(Vec::new());
        }

        let digest =
            compute_md5(rootfs, path).with_context(|| format!("hashing {path} for weak claim"))?;
        if let Some(id) = self.orphan_digest_index.get(&digest) {
            // SAFETY: the id from orphan_digest_index comes from self.components itself
            tracing::trace!(
                path = %path,
                component = self.components.get_index(id.0).unwrap().0,
                "reclaimed by digest"
            );
            Ok(vec![*id])
        } else {
            Ok(Vec::new())
        }
    }

    fn component_info(&self, id: ComponentId) -> ComponentInfo<'_> {
        let (name, (mtime, stability)) = self
            .components
            .get_index(id.0)
            // SAFETY: the ids we're given come from the IndexMap itself when we inserted the
            // element, so it must be valid.
            .expect("invalid ComponentId");
        ComponentInfo {
            name,
            mtime_clamp: *mtime,
            stability: *stability,
        }
    }
}

impl<I, S, E> Iterator for DebControlIterator<I>
where
    I: Iterator<Item = std::result::Result<S, E>>,
    S: AsRef<str>,
    E: std::error::Error + std::marker::Send + std::marker::Sync + 'static,
{
    type Item = Result<HashMap<String, String>>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut stanza = HashMap::new();
        let mut cur_field = String::new();

        // Debian control file format: https://www.debian.org/doc/debian-policy/ch-controlfields.html
        loop {
            match self.0.next() {
                Some(Ok(line)) => {
                    let line = line.as_ref();

                    if line.starts_with(char::is_whitespace) || line.is_empty() {
                        let line = line.trim_start();

                        if line.is_empty() {
                            return Some(Ok(stanza));
                        } else if !cur_field.is_empty() {
                            // SAFETY: cur_field is either empty or set to the value of a field name
                            // after it is inserted into the map
                            stanza
                                .get_mut(&cur_field)
                                .unwrap()
                                .push_str(&format!("\n{}", line));
                        } else {
                            return Some(Err(anyhow::anyhow!(
                                "Invalid Debian control syntax: leading whitespace without preceding field\nLine: {}",
                                line
                            )));
                        }
                    } else {
                        if let Some((field, value)) = line.split_once(':') {
                            stanza.insert(field.to_string(), value.trim().to_string());
                            cur_field = field.to_string();
                        } else {
                            return Some(Err(anyhow::anyhow!(
                                "Invalid Debian control field: {}",
                                line
                            )));
                        }
                    }
                }
                Some(Err(e)) => return Some(Err(anyhow::Error::from(e))),
                None => {
                    return if stanza.is_empty() {
                        None
                    } else {
                        Some(Ok(stanza))
                    };
                }
            }
        }
    }
}

impl FromStr for DebStatus {
    type Err = anyhow::Error;

    fn from_str(status_str: &str) -> Result<Self> {
        // See https://sources.debian.org/src/dpkg/1.23.7/lib/dpkg/pkg-namevalue.c#L82-92
        match status_str {
            "not-installed" => Ok(Self::NotInstalled),
            "config-files" => Ok(Self::ConfigFiles),
            "half-installed" => Ok(Self::HalfInstalled),
            "unpacked" => Ok(Self::Unpacked),
            "half-configured" => Ok(Self::HalfConfigured),
            "triggers-awaited" => Ok(Self::TriggersAwaited),
            "triggers-pending" => Ok(Self::TriggersPending),
            "installed" => Ok(Self::Installed),
            _ => Err(anyhow::anyhow!("Invalid dpkg status '{}'", status_str)),
        }
    }
}

impl TryFrom<HashMap<String, String>> for DebMetadata {
    type Error = anyhow::Error;

    fn try_from(mut pp: HashMap<String, String>) -> Result<Self> {
        let mut metadata = DebMetadata::default();

        metadata.name = pp
            .remove(DPKG_FIELD_PKG_NAME)
            .ok_or(anyhow::anyhow!("Database entry missing package name"))?;

        if let Some(arch) = pp.remove(DPKG_FIELD_PKG_ARCH) {
            metadata.architecture = if arch == "all" { None } else { Some(arch) };
        } else {
            anyhow::bail!("Package {} missing architecture field", &metadata.name);
        }

        if let Some(raw_status) = pp.get(DPKG_FIELD_PKG_STATUS) {
            let mut status_parts = raw_status.rsplit(" ");

            metadata.status = status_parts
                .next()
                .ok_or(anyhow::anyhow!(
                    "Package {} has invalid status field (missing configuration status)",
                    &metadata.name
                ))?
                .parse()?;
        } else {
            anyhow::bail!("Package {} missing status field", &metadata.name);
        }

        // Some packages lack the Source field, this is not an error condition
        metadata.source = pp
            .get(DPKG_FIELD_PKG_SOURCE)
            .map(|source| source.split_ascii_whitespace().next().map(str::to_owned)) // strip away version information
            .flatten();

        Ok(metadata)
    }
}

/// Determine if the given rootfs has a dpkg database
fn has_dpkg_db(rootfs: &Dir) -> Result<bool> {
    for path in [DPKG_STATUS_PATH, DPKG_INFO_PATH] {
        if rootfs
            .try_exists(path)
            .with_context(|| format!("checking for {path}"))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Reads a list of file paths from a file/byte stream source
fn read_file_list(file_list: impl Read) -> Result<Vec<Utf8PathBuf>> {
    BufReader::new(file_list)
        .lines()
        .map(|line_res| {
            line_res
                .map(|raw_path| Utf8PathBuf::from(raw_path))
                .map_err(|e| anyhow::Error::from(e))
        })
        .collect()
}

/// Reads a diversions file, mapping diverted file paths to their destination, and the package that
/// diverted the file (if applicable).
fn read_diversions(diversion_file: impl Read) -> Result<HashMap<Utf8PathBuf, DpkgFileDiversion>> {
    let mut diversion_lines = BufReader::new(diversion_file).lines();
    let mut diversions = HashMap::new();

    while let Some(divert_from) = diversion_lines.next() {
        let divert_from = divert_from?;
        let divert_to = diversion_lines
            .next()
            .ok_or(anyhow::anyhow!("Unexpected EOF in diversion file"))??;
        let divert_pkg = diversion_lines
            .next()
            .ok_or(anyhow::anyhow!("Unexpected EOF in diversion file"))??;

        *diversions.entry(divert_from.into()).or_default() = DpkgFileDiversion {
            to: divert_to.into(),
            owner: if divert_pkg != ":" {
                Some(divert_pkg)
            } else {
                None
            },
        };
    }

    return Ok(diversions);
}

/// Resolves a list of files to their canonical paths by resolving any diversions on the path (if
/// any) before canonicalizing away any symbolic links.
fn canonicalize_file_path(
    path: impl AsRef<Utf8Path>,
    canonicalizer: &mut Canonicalizer<'_>,
) -> Result<Utf8PathBuf> {
    let canonical = canonicalizer
        .canonicalize_parent_path(path.as_ref())
        .with_context(|| format!("canonicalizing {}", path.as_ref()));

    if let Ok(canonical) = &canonical
        && canonical != path.as_ref()
    {
        tracing::trace!(original = %path.as_ref(), canonical = %canonical, "path canonicalized");
    }

    canonical
}

/// Resolves a given path against a set of file diversions. If the given path matches a diversion
/// and the given package name does not own that diversion, the diverted path is returned.
/// Otherwise, the original input path is returned.
///
/// See: man dpkg-divert(1) (https://www.man7.org/linux/man-pages/man1/dpkg-divert.1.html)
fn resolve_diversion<'a>(
    path: &'a Utf8Path,
    diversions: &'a HashMap<Utf8PathBuf, DpkgFileDiversion>,
    pkg_name: &str,
) -> &'a Utf8Path {
    if let Some(diversion) = diversions.get(path) {
        if diversion.owner.as_ref().map(|s| s.as_str()) == Some(pkg_name) {
            // If the package owns the diversion, that most likely means it installed a new file to
            // the original path, so use that
            path
        } else {
            // Something else diverted this path, return the diverted path
            &diversion.to
        }
    } else {
        path
    }
}

/// Returns a list of UNIX timestamps for every entry in the given Debian changelog file, sorted in
/// reverse chronological order.
///
/// If the changelog is not in Debian format, this returns an empty list.
fn read_changelog_timestamps(changelog: impl Read) -> Result<Vec<u64>> {
    // There are changelog parsing libraries for Rust (in particular, `debian-changelog`), but they
    // strictly validate changelogs against the spec, and will error on noncompliant changelogs in
    // published packages. As we're only interested in the timestamps, we can simply filter for the
    // Debian-format changelog footer on each line and extract its timestamp, ignoring all other
    // input.
    let mut timestamps: Vec<u64> = BufReader::new(changelog).lines()
        .enumerate()
        .filter_map(|(i, line)| match line {
            // SAFETY: if CHANGELOG_FOOTER_RE is properly initialized, LazyLock::force() will never
            // panic. If it is uninitalized, panicking here is reasonable.
            Ok(line) => LazyLock::force(&CHANGELOG_FOOTER_RE)
                .captures(&line)
                .map(|caps| caps.get(1))
                .flatten()
                .map(|m| {
                    let date_str = m.as_str().trim();

                    // Use a relaxed form of RFC2822 format
                    DateTime::parse_from_str(date_str, "%A, %e %b %Y %T %z")
                        .map(|d| Some(d))
                        .or_else(|e| {
                            if e.kind() == ParseErrorKind::Impossible {
                                // trivally drop the day-of-week field in case it disagrees
                                // if the impossible timestamp can't be repaired, then just skip it
                                if let Some((_, no_weekday)) = date_str.split_once(char::is_whitespace) {
                                    match DateTime::parse_from_str(
                                        no_weekday,
                                        "%e %b %Y %T %z"
                                    ) {
                                        Ok(d) => Ok(Some(d)),
                                        Err(_) => {
                                            tracing::warn!(
                                                timestamp = date_str,
                                                "Ignoring impossible changelog timestamp",
                                            );
                                            Ok(None)
                                        },
                                    }
                                } else {
                                    tracing::warn!(
                                        timestamp = date_str,
                                        "Ignoring impossible changelog timestamp",
                                    );
                                    Ok(None)
                                }
                            } else {
                                Err(anyhow::Error::from(e))
                            }
                        })
                        .map(|date_opt| date_opt.map(|d| u64::try_from(d.timestamp()).unwrap_or(0u64)))
                        .with_context(|| format!(
                            "Error parsing changelog timestamp on line {}:\n\n  Input line: \"{}\"\n  Timestamp: \"{}\"\n",
                            i + 1,
                            line,
                            date_str,
                        ))
                        .transpose()
                })
                .flatten(),
            Err(e) => if e.kind() == io::ErrorKind::InvalidData && e.to_string().contains("UTF-8") {
                tracing::warn!("Encountered changelog line with invalid UTF-8 content, skipping");
                None
            } else {
                Some(Err(anyhow::Error::from(e)))
            },
        })
        .collect::<Result<Vec<u64>>>()?;

    // This list _should_ already be sorted, but the spec makes no guarantees.
    // Pass it through a reverse-order sort to be sure -- in most cases, this will not modify the
    // list; as of this writing slice::sort_by has an asymptotic that is no worse than checking if
    // the list is sorted beforehand.
    timestamps.sort_by(|a, b| b.cmp(a));

    Ok(timestamps)
}

/// Determine an effective "build timestamp" for a package by its file listing.
///
/// Debian packages do not include a build timestamp in their control files, so there is no
/// single source of truth for this. However, a build timestamp can _usually_ be derived from
/// the files installed by the package, by finding the most recent timestamp on these files.
///
/// This will return `Ok(None)` if none of the provided file paths exist (or an empty list is
/// provided).
fn determine_build_timestamp<I, P>(rootfs: &Dir, pkg_files: I) -> Result<Option<u64>>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Utf8Path>,
{
    pkg_files
        .into_iter()
        .filter_map(|path| {
            let path = path.as_ref().strip_prefix("/").unwrap_or(path.as_ref());
            if rootfs.is_file(path) {
                Some(
                    rootfs
                        .metadata(path)
                        .map_err(anyhow::Error::from)
                        .map(|metadata| metadata.modified().map_err(anyhow::Error::from))
                        .flatten(),
                )
            } else {
                None
            }
        })
        .max_by(|a, b| {
            if let (Ok(a), Ok(b)) = (a, b) {
                a.cmp(b)
            } else if a.is_ok() {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        })
        .map(|res| {
            res.map(|t| {
                t.duration_since(SystemClock::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .map_err(anyhow::Error::from)
            })
            .flatten()
        })
        .transpose()
}

/// Compute the MD5 digest of a file in the rootfs
fn compute_md5(rootfs: &Dir, path: &Utf8Path) -> Result<String> {
    let rel_path = path.strip_prefix("/").unwrap_or(path.as_ref());
    let mut file = rootfs
        .open(rel_path.as_str())
        .with_context(|| format!("opening {path} for hashing"))?;

    let mut hasher = Hasher::new(MessageDigest::md5()).context("creating MD5 hasher")?;
    std::io::copy(&mut file, &mut hasher).with_context(|| format!("hashing {path}"))?;

    let digest = hasher.finish().context("finalizing MD5 hash")?;
    Ok(hex::encode(digest))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::io::{self, Write};
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    use cap_std_ext::cap_std::{ambient_authority, fs::Dir};
    use flate2::{Compression, read::GzDecoder, write::GzEncoder};
    use tempfile::TempDir;

    use super::super::{FileInfo, FileType};
    use super::*;
    use crate::scan::Scanner;

    fn get_temp_rootfs() -> (TempDir, Dir) {
        let tempdir = tempfile::tempdir().unwrap();
        let rootfs = Dir::open_ambient_dir(tempdir.path(), ambient_authority()).unwrap();

        (tempdir, rootfs)
    }

    fn fixture(fixture_name: Option<&str>) -> tar::Archive<GzDecoder<std::fs::File>> {
        let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join(fixture_name.unwrap_or("debian-trixie-dpkgdb.tar.gz"));

        tar::Archive::new(GzDecoder::new(std::fs::File::open(fixture_path).unwrap()))
    }

    fn unpack_fixture(fixture_name: Option<&str>) -> (TempDir, Dir) {
        let (tempdir, rootfs) = get_temp_rootfs();
        fixture(fixture_name).unpack(tempdir.path()).unwrap();

        (tempdir, rootfs)
    }

    fn get_fixture_file<'a>(
        fixture_archive: &'a mut tar::Archive<GzDecoder<std::fs::File>>,
        path: impl AsRef<Path>,
    ) -> impl Read + 'a {
        fixture_archive
            .entries()
            .unwrap()
            .filter(|res| {
                if let Ok(entry) = res {
                    entry.path().unwrap() == path.as_ref()
                } else {
                    true
                }
            })
            .next()
            .unwrap()
            .unwrap()
    }

    fn get_package_paragraph<I, S, E>(
        status: DebControlIterator<I>,
        pkg_name: &str,
    ) -> HashMap<String, String>
    where
        I: Iterator<Item = std::result::Result<S, E>>,
        S: AsRef<str>,
        E: std::error::Error + std::marker::Send + std::marker::Sync + 'static,
    {
        status
            .filter(|pkg| {
                pkg.as_ref()
                    .unwrap()
                    .get(DPKG_FIELD_PKG_NAME)
                    .map(|name| name == pkg_name)
                    .unwrap_or(false)
            })
            .next()
            .unwrap()
            .unwrap()
    }

    fn populate_test_rootfs<'a, P: AsRef<Utf8Path>, I: IntoIterator<Item = P>>(
        rootfs: &'a Dir,
        file_map: &'a mut FileMap,
        paths: I,
    ) -> Canonicalizer<'a> {
        // add rootfs to file map
        file_map.insert(
            Utf8PathBuf::from("/"),
            FileInfo::from_metadata(
                &rootfs.dir_metadata().unwrap(),
                FileType::Directory,
                Vec::new(),
            ),
        );

        for path in paths.into_iter() {
            let path = path.as_ref().strip_prefix("/").unwrap_or(path.as_ref());

            if let Some(parent) = path.parent() {
                rootfs.create_dir_all(parent).unwrap();

                for ancestor in parent.ancestors() {
                    if ancestor.as_str().is_empty() {
                        continue;
                    }

                    file_map.insert(
                        Utf8Path::new("/").join(ancestor),
                        FileInfo::from_metadata(
                            &rootfs.open_dir(ancestor).unwrap().dir_metadata().unwrap(),
                            FileType::Directory,
                            Vec::new(),
                        ),
                    );
                }
            }
            let f = rootfs.create(path).unwrap();

            file_map.insert(
                Utf8Path::new("/").join(path),
                FileInfo::from_metadata(&f.metadata().unwrap(), FileType::File, Vec::new()),
            );
        }

        Canonicalizer::new(rootfs, file_map)
    }

    #[test]
    fn test_read_dpkg_status() {
        let mut fixture_archive = fixture(None);
        let mut pkgs = DebControlIterator(
            BufReader::new(get_fixture_file(
                &mut fixture_archive,
                "var/lib/dpkg/status",
            ))
            .lines(),
        );

        // check the first two packages in the status file
        let parsed_pkg = pkgs.next().unwrap().unwrap();
        assert_eq!(parsed_pkg[DPKG_FIELD_PKG_NAME], "adduser");
        assert_eq!(parsed_pkg[DPKG_FIELD_PKG_ARCH], "all");
        assert_eq!(parsed_pkg[DPKG_FIELD_PKG_STATUS], "install ok installed");
        assert_eq!(parsed_pkg["Multi-Arch"], "foreign");
        assert_eq!(parsed_pkg["Section"], "admin");
        assert_eq!(parsed_pkg["Priority"], "important");

        let parsed_pkg = pkgs.next().unwrap().unwrap();
        assert_eq!(parsed_pkg[DPKG_FIELD_PKG_NAME], "apt");
        assert_eq!(parsed_pkg[DPKG_FIELD_PKG_ARCH], "amd64");
        assert_eq!(parsed_pkg[DPKG_FIELD_PKG_STATUS], "install ok installed");
        assert_eq!(parsed_pkg["Section"], "admin");
        assert_eq!(parsed_pkg["Priority"], "required");
        assert_eq!(parsed_pkg["Recommends"], "ca-certificates");
        assert!(!parsed_pkg.contains_key("Multi-Arch"));

        // check the last package in the status file
        let parsed_pkg = pkgs.last().unwrap().unwrap();
        assert_eq!(parsed_pkg[DPKG_FIELD_PKG_NAME], "zlib1g");
        assert_eq!(parsed_pkg[DPKG_FIELD_PKG_ARCH], "amd64");
        assert!(parsed_pkg[DPKG_FIELD_PKG_SOURCE].starts_with("zlib"));
        assert_eq!(parsed_pkg[DPKG_FIELD_PKG_STATUS], "install ok installed");
        assert_eq!(parsed_pkg["Multi-Arch"], "same");
        assert_eq!(parsed_pkg["Section"], "libs");
        assert_eq!(parsed_pkg["Priority"], "optional");
    }

    #[test]
    fn test_parse_deb_metadata() {
        let mut fixture_archive = fixture(None);
        let mut pkgs = DebControlIterator(
            BufReader::new(get_fixture_file(
                &mut fixture_archive,
                "var/lib/dpkg/status",
            ))
            .lines(),
        );

        let metadata = DebMetadata::try_from(pkgs.next().unwrap().unwrap()).unwrap();
        assert_eq!(metadata.name, "adduser");
        assert!(metadata.architecture.is_none());
        assert!(metadata.source.is_none());
        assert_eq!(metadata.status, DebStatus::Installed);

        let metadata = DebMetadata::try_from(pkgs.last().unwrap().unwrap()).unwrap();
        assert_eq!(metadata.name, "zlib1g");
        assert_eq!(metadata.architecture, Some(String::from("amd64")));
        assert_eq!(metadata.source, Some(String::from("zlib")));
        assert_eq!(metadata.status, DebStatus::Installed);
    }

    #[test]
    fn test_parse_deb_metadata_missing_name() {
        let metadata = DebMetadata::try_from(HashMap::new());

        assert!(metadata.is_err());
        assert_eq!(
            metadata.unwrap_err().to_string(),
            "Database entry missing package name"
        );
    }

    #[test]
    fn test_parse_deb_metadata_missing_arch() {
        let metadata = DebMetadata::try_from(HashMap::from([(
            String::from(DPKG_FIELD_PKG_NAME),
            String::from("chunkah"),
        )]));

        assert!(metadata.is_err());
        assert_eq!(
            metadata.unwrap_err().to_string(),
            "Package chunkah missing architecture field"
        );
    }

    #[test]
    fn test_parse_deb_metadata_missing_status() {
        let metadata = DebMetadata::try_from(HashMap::from([
            (String::from(DPKG_FIELD_PKG_NAME), String::from("chunkah")),
            (String::from(DPKG_FIELD_PKG_ARCH), String::from("amd64")),
        ]));

        assert!(metadata.is_err());
        assert_eq!(
            metadata.unwrap_err().to_string(),
            "Package chunkah missing status field"
        );
    }

    #[test]
    fn test_deb_package_from_control() {
        const CRON_PLACEHOLDER_CHECKSUM: &str = "e5e12910bf011222160404d7bdb824f2";
        const CRONTAB_CHECKSUM: &str = "e34d8e317f0057ea65f179d5b35d699c";
        let (_tempdir, rootfs) = get_temp_rootfs();
        let mut file_map = FileMap::new();

        // make sure the config file paths actually exist in rootfs
        let expected_conffiles = HashSet::from([
            Utf8Path::new("/etc/cron.d/.placeholder"),
            Utf8Path::new("/etc/cron.daily/.placeholder"),
            Utf8Path::new("/etc/cron.hourly/.placeholder"),
            Utf8Path::new("/etc/cron.monthly/.placeholder"),
            Utf8Path::new("/etc/cron.weekly/.placeholder"),
            Utf8Path::new("/etc/cron.yearly/.placeholder"),
            Utf8Path::new("/etc/crontab"),
        ]);
        let mut canonicalizer = populate_test_rootfs(&rootfs, &mut file_map, &expected_conffiles);

        let mut fixture_archive = fixture(None);
        let cron_daemon_common = get_package_paragraph(
            DebControlIterator(
                BufReader::new(get_fixture_file(
                    &mut fixture_archive,
                    "var/lib/dpkg/status",
                ))
                .lines(),
            ),
            "cron-daemon-common",
        );

        let pkg = DebPackage::from_control(cron_daemon_common, &mut canonicalizer).unwrap();

        // test metadata
        assert_eq!(pkg.name(), "cron-daemon-common");
        assert!(pkg.architecture().is_none());
        assert_eq!(pkg.metadata.source, Some(String::from("cron")));
        assert_eq!(pkg.status(), DebStatus::Installed);

        // test conffiles
        assert_eq!(pkg.conffiles.len(), expected_conffiles.len());
        for (conffile, checksum) in pkg.conffiles.iter() {
            assert!(
                expected_conffiles.contains(&conffile.as_path()),
                "Conffile {} unexpected",
                conffile,
            );
            assert_eq!(
                checksum.as_str(),
                if conffile.file_name() == Some(".placeholder") {
                    CRON_PLACEHOLDER_CHECKSUM
                } else {
                    CRONTAB_CHECKSUM
                },
                "{}",
                conffile.as_str(),
            );
        }
    }

    #[test]
    fn test_read_missing_file_list() {
        let (_tempdir, rootfs) = get_temp_rootfs();
        let file_map = FileMap::new();
        let mut canonicalizer = Canonicalizer::new(&rootfs, &file_map);
        rootfs.create_dir_all("var/lib/dpkg/info").unwrap();

        let pkg = DebPackage {
            conffiles: HashMap::new(),
            metadata: DebMetadata {
                name: String::from("chunkah"),
                architecture: Some(String::from("amd64")),
                source: None,
                status: DebStatus::Installed,
            },
        };

        assert!(
            pkg.get_file_list(&HashMap::new(), &mut canonicalizer)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn test_read_file_list() {
        let (_tempdir, rootfs) = get_temp_rootfs();
        let mut fixture_archive = fixture(None);

        let vim_tiny_list_path = Utf8Path::new("var/lib/dpkg/info/vim-tiny.list");
        let mut vim_tiny_list = get_fixture_file(&mut fixture_archive, vim_tiny_list_path);

        // extract just a single file list from the archive
        rootfs
            .create_dir_all(vim_tiny_list_path.parent().unwrap())
            .unwrap();
        io::copy(
            &mut vim_tiny_list,
            &mut rootfs.create(vim_tiny_list_path).unwrap(),
        )
        .unwrap();

        // populate rootfs
        let files = vec![
            "/etc/vim/vimrc.tiny",
            "/usr/bin/vim.tiny",
            "/usr/share/bug/vim-tiny/presubj",
            "/usr/share/bug/vim-tiny/script",
            "/usr/share/doc/vim-tiny/changelog.Debian.gz",
            "/usr/share/doc/vim-tiny/changelog.gz",
            "/usr/share/doc/vim-tiny/copyright",
            "/usr/share/lintian/overrides/vim-tiny",
            "/usr/share/vim/vim91/doc/README.Debian",
            "/usr/share/vim/vim91/doc/help.txt",
            "/usr/share/vim/vim91/doc/tags",
        ];
        let mut file_map = FileMap::new();
        let mut canonicalizer = populate_test_rootfs(&rootfs, &mut file_map, files.as_slice());

        let vim_tiny = DebPackage {
            conffiles: HashMap::from([(
                Utf8PathBuf::from("/etc/vim/vimrc.tiny"),
                String::from("2eef1685cce57398be3763940dbced84"),
            )]),
            metadata: DebMetadata {
                name: String::from("vim-tiny"),
                architecture: Some(String::from("amd64")),
                source: Some(String::from("vim")),
                status: DebStatus::Installed,
            },
        };

        assert_eq!(
            vim_tiny
                .get_file_list(&HashMap::new(), &mut canonicalizer)
                .unwrap(),
            file_map
                .keys()
                .filter(|path| !vim_tiny.conffiles.contains_key(path.as_path()))
                .map(Utf8PathBuf::clone)
                .collect::<Vec<Utf8PathBuf>>()
        );
    }

    #[test]
    fn test_read_file_list_with_diversions() {
        let (_tempdir, rootfs) = get_temp_rootfs();
        let mut fixture_archive = fixture(None);

        let vim_tiny_list_path = Utf8Path::new("var/lib/dpkg/info/vim-tiny.list");
        let mut vim_tiny_list = get_fixture_file(&mut fixture_archive, vim_tiny_list_path);

        // extract just a single file list from the archive
        rootfs
            .create_dir_all(vim_tiny_list_path.parent().unwrap())
            .unwrap();
        io::copy(
            &mut vim_tiny_list,
            &mut rootfs.create(vim_tiny_list_path).unwrap(),
        )
        .unwrap();

        // populate rootfs
        let files = vec![
            "/etc/vim/vimrc.tiny",
            "/usr/bin/vim.tiny",
            "/usr/share/bug/vim-tiny/presubj",
            "/usr/share/bug/vim-tiny/script",
            "/usr/share/doc/vim-tiny/changelog.Debian.gz",
            "/usr/share/doc/vim-tiny/changelog.gz",
            "/usr/share/doc/vim-tiny/copyright",
            "/usr/share/lintian/overrides/vim-tiny",
            "/usr/share/vim/vim91/doc/README.Debian",
            "/usr/share/vim/vim91/doc/help.txt.vim-tiny",
            "/usr/share/vim/vim91/doc/tags.vim-tiny",
        ];
        let mut file_map = FileMap::new();
        let mut canonicalizer = populate_test_rootfs(&rootfs, &mut file_map, &files);

        let vim_tiny = DebPackage {
            conffiles: HashMap::from([(
                Utf8PathBuf::from("/etc/vim/vimrc.tiny"),
                String::from("2eef1685cce57398be3763940dbced84"),
            )]),
            metadata: DebMetadata {
                name: String::from("vim-tiny"),
                architecture: Some(String::from("amd64")),
                source: Some(String::from("vim")),
                status: DebStatus::Installed,
            },
        };
        let diversions = HashMap::from([
            (
                Utf8PathBuf::from("/usr/share/vim/vim91/doc/help.txt"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/usr/share/vim/vim91/doc/help.txt.vim-tiny"),
                    owner: Some(String::from("vim-runtime")),
                },
            ),
            (
                Utf8PathBuf::from("/usr/share/vim/vim91/doc/tags"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/usr/share/vim/vim91/doc/tags.vim-tiny"),
                    owner: Some(String::from("vim-runtime")),
                },
            ),
        ]);

        assert_eq!(
            vim_tiny
                .get_file_list(&diversions, &mut canonicalizer)
                .unwrap(),
            file_map
                .keys()
                .filter(|path| !vim_tiny.conffiles.contains_key(path.as_path()))
                .map(Utf8PathBuf::clone)
                .collect::<Vec<Utf8PathBuf>>()
        );
    }

    #[test]
    fn test_changelog_timestamps_no_pkg_doc() {
        let (_tempdir, rootfs) = get_temp_rootfs();
        rootfs.create_dir_all("usr/share/doc").unwrap();

        let pkg = DebPackage {
            conffiles: HashMap::new(),
            metadata: DebMetadata {
                name: String::from("chunkah"),
                architecture: Some(String::from("amd64")),
                source: None,
                status: DebStatus::Installed,
            },
        };

        assert!(pkg.changelog_timestamps(&rootfs).unwrap().is_empty());
    }

    #[test]
    fn test_changelog_timestamps_no_pkg_changelog() {
        let (_tempdir, rootfs) = get_temp_rootfs();
        rootfs.create_dir_all("usr/share/doc/chunkah").unwrap();

        let pkg = DebPackage {
            conffiles: HashMap::new(),
            metadata: DebMetadata {
                name: String::from("chunkah"),
                architecture: Some(String::from("amd64")),
                source: None,
                status: DebStatus::Installed,
            },
        };

        assert!(pkg.changelog_timestamps(&rootfs).unwrap().is_empty());
    }

    #[test]
    fn test_changelog_timestamps_no_debian_format() {
        let (_tempdir, rootfs) = get_temp_rootfs();
        let changelog_path =
            Utf8Path::new("usr/share/doc/chunkah").join(DPKG_CHANGELOG_FILENAMES[0]);

        rootfs
            .create_dir_all(changelog_path.parent().unwrap())
            .unwrap();

        {
            // write something not in Debian format to a changelog file that may not be in Debian
            // format
            let mut changelog = GzEncoder::new(
                rootfs.create(changelog_path).unwrap(),
                Compression::default(),
            );
            changelog
                .write_all(b"   Not\n--a\n<Debian@changelog>\n")
                .unwrap();
        }

        let pkg = DebPackage {
            conffiles: HashMap::new(),
            metadata: DebMetadata {
                name: String::from("chunkah"),
                architecture: Some(String::from("amd64")),
                source: None,
                status: DebStatus::Installed,
            },
        };

        assert!(pkg.changelog_timestamps(&rootfs).unwrap().is_empty());
    }

    #[test]
    fn test_changelog_timestamps_changelog_debian_gz() {
        let (_tempdir, rootfs) = unpack_fixture(None);
        let sed = DebPackage {
            conffiles: HashMap::new(),
            metadata: DebMetadata::try_from(get_package_paragraph(
                DebControlIterator(
                    BufReader::new(rootfs.open("var/lib/dpkg/status").unwrap()).lines(),
                ),
                "sed",
            ))
            .unwrap(),
        };

        let timestamps = sed.changelog_timestamps(&rootfs).unwrap();

        // regenerate this list (and others in other test cases) with:
        //     tar -xzOf tests/fixtures/debian-trixie-dpkgdb.tar.gz \
        //       usr/share/doc/sed/changelog.Debian.gz \
        //     | gunzip -c - | grep -E '^ --' | sed 's/^.\+>  //' \
        //     | xargs -n 1 -d '\n' date +%s -d | sort -nr
        let expected_timestamps = vec![1776757665, 1704152234, 1672948525, 1671626670, 1630414513];

        assert_eq!(timestamps, expected_timestamps);
    }

    #[test]
    fn test_changelog_timestamps_changelog_gz() {
        let (_tempdir, rootfs) = unpack_fixture(None);
        let adduser = DebPackage {
            conffiles: HashMap::new(), // there are conffiles for adduser but this test doesn't care
            metadata: DebMetadata::try_from(get_package_paragraph(
                DebControlIterator(
                    BufReader::new(rootfs.open("var/lib/dpkg/status").unwrap()).lines(),
                ),
                "adduser",
            ))
            .unwrap(),
        };

        let timestamps = adduser.changelog_timestamps(&rootfs).unwrap();
        let expected_timestamps = vec![
            1746555946, 1746189596, 1743168067, 1742636454, 1742622713, 1742566410, 1742476886,
            1741444082, 1741118233, 1741027103, 1740473987, 1740258695, 1740207380, 1740085317,
            1730485194, 1687893743, 1687891681, 1687612928, 1685030075, 1684272432, 1678308342,
            1675768116, 1671984691, 1662407878, 1661283601, 1661110929, 1660051197, 1658822272,
            1658519445, 1658383813, 1657737000, 1647264060, 1646516097, 1646303770,
        ];

        assert_eq!(timestamps, expected_timestamps);
    }

    #[test]
    fn test_changelog_timestamps_news_gz() {
        let (_tempdir, rootfs) = unpack_fixture(None);
        let sensible_utils = DebPackage {
            conffiles: HashMap::new(),
            metadata: DebMetadata::try_from(get_package_paragraph(
                DebControlIterator(
                    BufReader::new(rootfs.open("var/lib/dpkg/status").unwrap()).lines(),
                ),
                "whiptail",
            ))
            .unwrap(),
        };

        // delete everything but NEWS.gz from the directory to force it to take precedence
        rootfs
            .open_dir("usr/share/doc/whiptail")
            .unwrap()
            .entries()
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .map(|e| e.file_name() != OsStr::new("NEWS.gz"))
                    .unwrap_or(true)
            })
            .for_each(|entry| entry.unwrap().remove_file().unwrap());

        let timestamps = sensible_utils.changelog_timestamps(&rootfs).unwrap();
        let expected_timestamps = vec![1521464842];

        assert_eq!(timestamps, expected_timestamps);
    }

    #[test]
    fn test_get_orphan_hashes_no_files_orphaned() {
        let (_tempdir, rootfs) = unpack_fixture(None);

        // populate rootfs
        let mut file_map = FileMap::new();
        let mut canonicalizer = populate_test_rootfs(
            &rootfs,
            &mut file_map,
            &[
                "/usr/bin/vim.tiny",
                "/usr/share/bug/vim-tiny/presubj",
                "/usr/share/bug/vim-tiny/script",
                "/usr/share/doc/vim-tiny/changelog.Debian.gz",
                "/usr/share/doc/vim-tiny/changelog.gz",
                "/usr/share/doc/vim-tiny/copyright",
                "/usr/share/lintian/overrides/vim-tiny",
                "/usr/share/vim/vim91/doc/README.Debian",
                "/usr/share/vim/vim91/doc/help.txt",
                "/usr/share/vim/vim91/doc/tags",
            ],
        );

        let vim_tiny = DebPackage::from_control(
            get_package_paragraph(
                DebControlIterator(
                    BufReader::new(rootfs.open("var/lib/dpkg/status").unwrap()).lines(),
                ),
                "vim-tiny",
            ),
            &mut canonicalizer,
        )
        .unwrap();

        assert!(
            vim_tiny
                .get_orphan_hashes(&rootfs, &file_map, &HashMap::new(),)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn test_get_orphan_hashes_some_files_orphaned() {
        let (_tempdir, rootfs) = unpack_fixture(None);

        // populate rootfs
        let mut file_map = FileMap::new();
        let mut canonicalizer = populate_test_rootfs(
            &rootfs,
            &mut file_map,
            &[
                "/usr/bin/vim.tiny",
                "/usr/share/bug/vim-tiny/presubj",
                "/usr/share/bug/vim-tiny/script",
                "/usr/share/doc/vim-tiny/changelog.Debian.gz",
                "/usr/share/doc/vim-tiny/changelog.gz",
                "/usr/share/doc/vim-tiny/copyright",
                "/usr/share/lintian/overrides/vim-tiny",
            ],
        );

        let vim_tiny = DebPackage::from_control(
            get_package_paragraph(
                DebControlIterator(
                    BufReader::new(rootfs.open("var/lib/dpkg/status").unwrap()).lines(),
                ),
                "vim-tiny",
            ),
            &mut canonicalizer,
        )
        .unwrap();

        let orphans = vim_tiny
            .get_orphan_hashes(&rootfs, &file_map, &HashMap::new())
            .unwrap();

        assert_eq!(
            orphans
                .iter()
                .map(|s| s.as_str())
                .collect::<HashSet<&str>>(),
            HashSet::from([
                "43263a985cd7e3073ebf89ee0ee045f2", // /usr/share/vim/vim91/doc/README.Debian
                "50187ea43bfb3b7859ae6b966a1c64bc", // /usr/share/vim/vim91/doc/help.txt
                "836d65467ff06eae8348c10424c8030e", // /usr/share/vim/vim91/doc/tags
            ]),
        );
    }

    #[test]
    fn test_get_orphan_hashes_all_files_orphaned() {
        let (_tempdir, rootfs) = unpack_fixture(None);

        let file_map = FileMap::new();
        let mut canonicalizer = Canonicalizer::new(&rootfs, &file_map);

        let vim_tiny = DebPackage::from_control(
            get_package_paragraph(
                DebControlIterator(
                    BufReader::new(rootfs.open("var/lib/dpkg/status").unwrap()).lines(),
                ),
                "vim-tiny",
            ),
            &mut canonicalizer,
        )
        .unwrap();

        let orphans = vim_tiny
            .get_orphan_hashes(&rootfs, &file_map, &HashMap::new())
            .unwrap();

        assert_eq!(
            orphans
                .iter()
                .map(|s| s.as_str())
                .collect::<HashSet<&str>>(),
            HashSet::from([
                "77a993456b401b9e191c82cf54d1524a", // /usr/bin/vim.tiny
                "8fca4b35618057e97c517350bc623d82", // /usr/share/bug/vim-tiny/presubj
                "3bf849d905a93ddc7f7703774131a8f2", // /usr/share/bug/vim-tiny/script
                "d1b4a4d0867dc06a316c760a78fab533", // /usr/share/doc/vim-tiny/changelog.Debian.gz
                "cc73dfd4b7f4d29760d6043a4cd296b8", // /usr/share/doc/vim-tiny/changelog.gz
                "56f3227d93ea0546dbe3e8497cbf502a", // /usr/share/doc/vim-tiny/copyright
                "f381287c7625caed99e744dc236b31f9", // /usr/share/lintian/overrides/vim-tiny
                "43263a985cd7e3073ebf89ee0ee045f2", // /usr/share/vim/vim91/doc/README.Debian
                "50187ea43bfb3b7859ae6b966a1c64bc", // /usr/share/vim/vim91/doc/help.txt
                "836d65467ff06eae8348c10424c8030e", // /usr/share/vim/vim91/doc/tags
            ]),
        );
    }

    #[test]
    fn test_get_orphan_hashes_handles_diversions() {
        let (_tempdir, rootfs) = unpack_fixture(None);

        // populate rootfs
        let mut file_map = FileMap::new();
        let mut canonicalizer = populate_test_rootfs(
            &rootfs,
            &mut file_map,
            &[
                "/usr/bin/vim.tiny",
                "/usr/share/bug/vim-tiny/presubj",
                "/usr/share/bug/vim-tiny/script",
                "/usr/share/doc/vim-tiny/changelog.Debian.gz",
                "/usr/share/doc/vim-tiny/changelog.gz",
                "/usr/share/doc/vim-tiny/copyright",
                "/usr/share/lintian/overrides/vim-tiny",
                "/usr/share/vim/vim91/doc/README.Debian",
                "/usr/share/vim/vim91/doc/help.txt.vim-tiny",
                "/usr/share/vim/vim91/doc/tags.vim-tiny",
            ],
        );

        let vim_tiny = DebPackage::from_control(
            get_package_paragraph(
                DebControlIterator(
                    BufReader::new(rootfs.open("var/lib/dpkg/status").unwrap()).lines(),
                ),
                "vim-tiny",
            ),
            &mut canonicalizer,
        )
        .unwrap();

        assert!(
            vim_tiny
                .get_orphan_hashes(
                    &rootfs,
                    &file_map,
                    &HashMap::from([
                        (
                            Utf8PathBuf::from("/usr/share/vim/vim91/doc/help.txt"),
                            DpkgFileDiversion {
                                to: Utf8PathBuf::from("/usr/share/vim/vim91/doc/help.txt.vim-tiny"),
                                owner: Some(String::from("vim-runtime")),
                            },
                        ),
                        (
                            Utf8PathBuf::from("/usr/share/vim/vim91/doc/tags"),
                            DpkgFileDiversion {
                                to: Utf8PathBuf::from("/usr/share/vim/vim91/doc/tags.vim-tiny"),
                                owner: Some(String::from("vim-runtime")),
                            },
                        ),
                    ]),
                )
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn test_get_orphan_hashes_diversion_owner() {
        let (_tempdir, rootfs) = unpack_fixture(None);

        // populate rootfs
        let mut file_map = FileMap::new();
        let mut canonicalizer = populate_test_rootfs(
            &rootfs,
            &mut file_map,
            &[
                "/usr/bin/vim.tiny",
                "/usr/share/bug/vim-tiny/presubj",
                "/usr/share/bug/vim-tiny/script",
                "/usr/share/doc/vim-tiny/changelog.Debian.gz",
                "/usr/share/doc/vim-tiny/changelog.gz",
                "/usr/share/doc/vim-tiny/copyright",
                "/usr/share/lintian/overrides/vim-tiny",
                "/usr/share/vim/vim91/doc/README.Debian",
                "/usr/share/vim/vim91/doc/help.txt",
                "/usr/share/vim/vim91/doc/tags",
            ],
        );

        let vim_tiny = DebPackage::from_control(
            get_package_paragraph(
                DebControlIterator(
                    BufReader::new(rootfs.open("var/lib/dpkg/status").unwrap()).lines(),
                ),
                "vim-tiny",
            ),
            &mut canonicalizer,
        )
        .unwrap();

        assert!(
            vim_tiny
                .get_orphan_hashes(
                    &rootfs,
                    &file_map,
                    &HashMap::from([
                        (
                            Utf8PathBuf::from("/usr/share/vim/vim91/doc/help.txt"),
                            DpkgFileDiversion {
                                to: Utf8PathBuf::from(
                                    "/usr/share/vim/vim91/doc/help.txt.vim-runtime"
                                ),
                                owner: Some(String::from("vim-tiny")),
                            },
                        ),
                        (
                            Utf8PathBuf::from("/usr/share/vim/vim91/doc/tags"),
                            DpkgFileDiversion {
                                to: Utf8PathBuf::from("/usr/share/vim/vim91/doc/tags.vim-runtime"),
                                owner: Some(String::from("vim-tiny")),
                            },
                        ),
                    ]),
                )
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn test_load_from_dpkg_db() {
        let (_tempdir, rootfs) = unpack_fixture(None);
        let files = Scanner::new(&rootfs).scan().unwrap();
        // let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();

        let repo = DpkgRepo::load(&rootfs, &files, 0).unwrap().unwrap();

        // Test paths that are known to be claimed by the test fixture
        let claims = repo.strong_claims_for_path(
            Utf8Path::new("/usr/bin/passwd"),
            &FileInfo::dummy(FileType::File),
        );
        assert!(!claims.is_empty(), "/usr/bin/passwd should be claimed");
        assert_eq!(repo.component_info(claims[0]).name, "shadow");

        let claims = repo.strong_claims_for_path(
            Utf8Path::new("/usr/share/vim/vim91"),
            &FileInfo::dummy(FileType::Directory),
        );
        assert!(!claims.is_empty(), "/usr/share/vim/vim91 should be claimed");
        assert_eq!(repo.component_info(claims[0]).name, "vim");

        let claims = repo.strong_claims_for_path(
            Utf8Path::new("/usr/lib/apt/apt-helper"),
            &FileInfo::dummy(FileType::File),
        );
        assert!(
            !claims.is_empty(),
            "/usr/lib/apt/apt-helper should be claimed"
        );
        assert_eq!(repo.component_info(claims[0]).name, "apt");
    }

    #[test]
    fn test_weak_claims_for_path() {
        let (_tempdir, rootfs) = get_temp_rootfs();

        let pkgs = vec![DebPackage {
            conffiles: HashMap::new(),
            metadata: DebMetadata {
                name: String::from("bash"),
                architecture: Some(String::from("amd64")),
                source: Some(String::from("bash")),
                status: DebStatus::Installed,
            },
        }];

        // Write a file at a "moved" path. The rootfs has no /usr/bin/bash, so that file in the
        // package's file list is orphaned. The file's recorded digest is written out to match the
        // digest of the "moved" file so the bash component reclaims it.
        let moved_path = Utf8Path::new("/moved/bash");
        rootfs
            .create_dir_all(moved_path.parent().unwrap().strip_prefix("/").unwrap())
            .unwrap();
        let content = "x".repeat(1024);
        rootfs
            .write(moved_path.strip_prefix("/").unwrap(), &content)
            .unwrap();
        let digest = compute_md5(&rootfs, moved_path).unwrap();

        rootfs.create_dir_all("var/lib/dpkg/info").unwrap();
        rootfs
            .write("var/lib/dpkg/info/bash.list", "/usr/bin/bash")
            .unwrap();
        rootfs
            .write(
                "var/lib/dpkg/info/bash.md5sums",
                format!("{}  usr/bin/bash", digest),
            )
            .unwrap();

        let files = Scanner::new(&rootfs).scan().unwrap();
        let mut canonicalizer = Canonicalizer::new(&rootfs, &files);
        let repo = DpkgRepo::load_from_pkgs(pkgs, HashMap::new(), &mut canonicalizer, 0).unwrap();

        let claims = repo
            .weak_claims_for_path(&rootfs, moved_path, &files[moved_path])
            .unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(repo.component_info(claims[0]).name, "bash");
    }

    #[test]
    fn test_weak_claims_for_path_ambiguous() {
        let (_tempdir, rootfs) = get_temp_rootfs();

        let pkgs = vec![
            DebPackage {
                conffiles: HashMap::new(),
                metadata: DebMetadata {
                    name: String::from("bash"),
                    architecture: Some(String::from("amd64")),
                    source: Some(String::from("bash")),
                    status: DebStatus::Installed,
                },
            },
            DebPackage {
                conffiles: HashMap::new(),
                metadata: DebMetadata {
                    name: String::from("libc6"),
                    architecture: Some(String::from("amd64")),
                    source: Some(String::from("glibc")),
                    status: DebStatus::Installed,
                },
            },
        ];

        // Write a file and set two packages from different components to have the same orphaned
        // digest. (/usr/bin/bash from bash and /usr/lib/x86_64-linux-gnu/libc.so.6 from glibc)
        let ambiguous_path = Utf8Path::new("/data.bin");
        let content = "x.".repeat(1024);
        rootfs
            .write(ambiguous_path.strip_prefix("/").unwrap(), &content)
            .unwrap();
        let digest = compute_md5(&rootfs, ambiguous_path).unwrap();

        rootfs.create_dir_all("var/lib/dpkg/info").unwrap();
        rootfs
            .write("var/lib/dpkg/info/bash.list", "/usr/bin/bash")
            .unwrap();
        rootfs
            .write(
                "var/lib/dpkg/info/bash.md5sums",
                format!("{}  usr/bin/bash", digest),
            )
            .unwrap();
        rootfs
            .write(
                "var/lib/dpkg/info/libc6:amd64.list",
                "/usr/lib/x86_64-linux-gnu/libc.so.6",
            )
            .unwrap();
        rootfs
            .write(
                "var/lib/dpkg/info/libc6:amd64.md5sums",
                format!("{}  usr/lib/x86_64-linux-gnu/libc.so.6", digest),
            )
            .unwrap();

        let files = Scanner::new(&rootfs).scan().unwrap();
        let mut canonicalizer = Canonicalizer::new(&rootfs, &files);
        let repo = DpkgRepo::load_from_pkgs(pkgs, HashMap::new(), &mut canonicalizer, 0).unwrap();

        let claims = repo
            .weak_claims_for_path(
                &rootfs,
                ambiguous_path,
                &files[Utf8Path::new(ambiguous_path)],
            )
            .unwrap();
        assert!(claims.is_empty(), "ambiguous digest should not be claimed");
    }

    #[test]
    fn detects_fs_with_dpkg_database() {
        let (_tempdir, rootfs) = unpack_fixture(None);
        assert!(has_dpkg_db(&rootfs).unwrap())
    }

    #[test]
    fn ignores_fs_without_dpkg_database() {
        let (_tempdir, rootfs) = unpack_fixture(Some("arch-pkgdb.tar.gz"));
        assert!(!has_dpkg_db(&rootfs).unwrap())
    }

    #[test]
    fn test_read_diversions() {
        let expected_diversions: HashMap<Utf8PathBuf, DpkgFileDiversion> = HashMap::from([
            (
                Utf8PathBuf::from("/lib/x86_64-linux-gnu/libhistory.so.8.2"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/lib/x86_64-linux-gnu/libhistory.so.8.2.usr-is-merged"),
                    owner: Some(String::from("libreadline8t64")),
                },
            ),
            (
                Utf8PathBuf::from("/lib/x86_64-linux-gnu/libreadline.so.8"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/lib/x86_64-linux-gnu/libreadline.so.8.usr-is-merged"),
                    owner: Some(String::from("libreadline8t64")),
                },
            ),
            (
                Utf8PathBuf::from("/lib/x86_64-linux-gnu/libe2p.so.2"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/lib/x86_64-linux-gnu/libe2p.so.2.usr-is-merged"),
                    owner: Some(String::from("libext2fs2t64")),
                },
            ),
            (
                Utf8PathBuf::from("/lib/x86_64-linux-gnu/libext2fs.so.2.4"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/lib/x86_64-linux-gnu/libext2fs.so.2.4.usr-is-merged"),
                    owner: Some(String::from("libext2fs2t64")),
                },
            ),
            (
                Utf8PathBuf::from("/lib64/ld-linux-x86-64.so.2"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/lib64/ld-linux-x86-64.so.2.usr-is-merged"),
                    owner: Some(String::from("libc6")),
                },
            ),
            (
                Utf8PathBuf::from("/lib/x86_64-linux-gnu/libext2fs.so.2"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/lib/x86_64-linux-gnu/libext2fs.so.2.usr-is-merged"),
                    owner: Some(String::from("libext2fs2t64")),
                },
            ),
            (
                Utf8PathBuf::from("/lib/x86_64-linux-gnu/libhistory.so.8"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/lib/x86_64-linux-gnu/libhistory.so.8.usr-is-merged"),
                    owner: Some(String::from("libreadline8t64")),
                },
            ),
            (
                Utf8PathBuf::from("/lib/x86_64-linux-gnu/libreadline.so.8.2"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/lib/x86_64-linux-gnu/libreadline.so.8.2.usr-is-merged"),
                    owner: Some(String::from("libreadline8t64")),
                },
            ),
            (
                Utf8PathBuf::from("/lib/x86_64-linux-gnu/libe2p.so.2.3"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/lib/x86_64-linux-gnu/libe2p.so.2.3.usr-is-merged"),
                    owner: Some(String::from("libext2fs2t64")),
                },
            ),
            (
                Utf8PathBuf::from("/libx32"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/.libx32.usr-is-merged"),
                    owner: Some(String::from("base-files")),
                },
            ),
            (
                Utf8PathBuf::from("/lib32"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/.lib32.usr-is-merged"),
                    owner: Some(String::from("base-files")),
                },
            ),
            (
                Utf8PathBuf::from("/libo32"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/.libo32.usr-is-merged"),
                    owner: Some(String::from("base-files")),
                },
            ),
            (
                Utf8PathBuf::from("/lib/x86_64-linux-gnu/libtirpc.so.3"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/lib/x86_64-linux-gnu/libtirpc.so.3.usr-is-merged"),
                    owner: Some(String::from("libtirpc3t64")),
                },
            ),
            (
                Utf8PathBuf::from("/lib/x86_64-linux-gnu/libtirpc.so.3.0.0"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/lib/x86_64-linux-gnu/libtirpc.so.3.0.0.usr-is-merged"),
                    owner: Some(String::from("libtirpc3t64")),
                },
            ),
        ]);

        let mut fixture_archive = fixture(None);
        let diversions = read_diversions(get_fixture_file(
            &mut fixture_archive,
            "var/lib/dpkg/diversions",
        ))
        .unwrap();
        assert_eq!(diversions, expected_diversions);
    }

    #[test]
    fn resolve_diversion_pkg_diverted() {
        let diversions = HashMap::from([
            (
                Utf8PathBuf::from("/usr/share/vim/vim91/doc/help.txt"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/usr/share/vim/vim91/doc/help.txt.vim-tiny"),
                    owner: Some(String::from("vim-runtime")),
                },
            ),
            (
                Utf8PathBuf::from("/usr/share/vim/vim91/doc/tags"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/usr/share/vim/vim91/doc/tags.vim-tiny"),
                    owner: Some(String::from("vim-runtime")),
                },
            ),
        ]);

        let resolved = resolve_diversion(
            Utf8Path::new("/usr/share/vim/vim91/doc/help.txt"),
            &diversions,
            "vim-tiny",
        );
        assert_eq!(
            resolved,
            Utf8Path::new("/usr/share/vim/vim91/doc/help.txt.vim-tiny")
        );

        let resolved = resolve_diversion(
            Utf8Path::new("/usr/share/vim/vim91/doc/tags"),
            &diversions,
            "vim-tiny",
        );
        assert_eq!(
            resolved,
            Utf8Path::new("/usr/share/vim/vim91/doc/tags.vim-tiny")
        );
    }

    #[test]
    fn resolve_diversion_pkg_not_diverted() {
        let diversions = HashMap::from([
            (
                Utf8PathBuf::from("/usr/share/vim/vim91/doc/help.txt"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/usr/share/vim/vim91/doc/help.txt.vim-tiny"),
                    owner: Some(String::from("vim-runtime")),
                },
            ),
            (
                Utf8PathBuf::from("/usr/share/vim/vim91/doc/tags"),
                DpkgFileDiversion {
                    to: Utf8PathBuf::from("/usr/share/vim/vim91/doc/tags.vim-tiny"),
                    owner: Some(String::from("vim-runtime")),
                },
            ),
        ]);

        let resolved = resolve_diversion(
            Utf8Path::new("/usr/share/vim/vim91/doc/help.txt"),
            &diversions,
            "vim-runtime",
        );
        assert_eq!(resolved, Utf8Path::new("/usr/share/vim/vim91/doc/help.txt"));

        let resolved = resolve_diversion(
            Utf8Path::new("/usr/share/vim/vim91/doc/tags"),
            &diversions,
            "vim-runtime",
        );
        assert_eq!(resolved, Utf8Path::new("/usr/share/vim/vim91/doc/tags"));
    }

    #[test]
    fn resolve_diversion_local_diversion() {
        let diversions = HashMap::from([(
            Utf8PathBuf::from("/usr/sbin/grub-install"),
            DpkgFileDiversion {
                to: Utf8PathBuf::from("/usr/sbin/grub-install.distrib"),
                owner: None,
            },
        )]);

        let resolved = resolve_diversion(
            Utf8Path::new("/usr/sbin/grub-install"),
            &diversions,
            "grub2-common",
        );
        assert_eq!(resolved, Utf8Path::new("/usr/sbin/grub-install.distrib"));
    }

    #[test]
    fn resolve_diversion_not_diverted() {
        let diversions = HashMap::from([(
            Utf8PathBuf::from("/usr/sbin/grub-install"),
            DpkgFileDiversion {
                to: Utf8PathBuf::from("/usr/sbin/grub-install.distrib"),
                owner: None,
            },
        )]);

        let resolved = resolve_diversion(Utf8Path::new("/usr/bin/bash"), &diversions, "bash");
        assert_eq!(resolved, Utf8Path::new("/usr/bin/bash"));
    }

    #[test]
    fn test_read_changelog_timestamps() {
        let mut fixture_archive = fixture(None);
        let gzip_changelog = GzDecoder::new(get_fixture_file(
            &mut fixture_archive,
            "usr/share/doc/gzip/changelog.Debian.gz",
        ));

        let timestamps = read_changelog_timestamps(gzip_changelog).unwrap();
        let expected_timestamps = vec![
            1737087524, 1732966337, 1710003898, 1649557346, 1614727816, 1614391912, 1584637306,
            1582667788,
        ];

        assert_eq!(timestamps, expected_timestamps);
    }

    #[test]
    fn test_read_changelog_timestamps_disordered() {
        let disordered_changelog = std::fs::File::open(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests")
                .join("fixtures")
                .join("changelog.disordered.Debian"),
        )
        .unwrap();

        let timestamps = read_changelog_timestamps(disordered_changelog).unwrap();
        let expected_timestamps = vec![1780933147, 1777900699, 1776914909];

        assert_eq!(timestamps, expected_timestamps);
    }

    #[test]
    fn determine_build_timestamp_none_for_empty_package() {
        let (_tmp, rootfs) = get_temp_rootfs();

        let build_timestamp = determine_build_timestamp(&rootfs, &Vec::<Utf8PathBuf>::new());
        assert!(build_timestamp.is_ok());
        assert_eq!(build_timestamp.unwrap(), None);
    }

    #[test]
    fn determine_build_timestamp_none_for_missing_files() {
        let (_tmp, rootfs) = get_temp_rootfs();

        let build_timestamp = determine_build_timestamp(
            &rootfs,
            [
                "/usr/bin/chunkah",
                "/usr/lib/chunkah/test.file",
                "/usr/share/doc/chunkah/changelog.Debian.gz",
            ]
            .iter()
            .map(Utf8Path::new),
        );
        assert!(build_timestamp.is_ok());
        assert_eq!(build_timestamp.unwrap(), None);
    }

    #[test]
    fn determine_build_timestamp_returns_timestamp_of_newest_file() {
        let (_tmp, rootfs) = get_temp_rootfs();

        let paths: Vec<Utf8PathBuf> = [
            "/usr/bin/chunkah",
            "/usr/lib/chunkah/test.file",
            "/usr/share/doc/chunkah/changelog.Debian.gz",
        ]
        .iter()
        .map(Utf8PathBuf::from)
        .collect();

        let file_mod_time_delta = Duration::from_hours(168); // 1 week
        let mut cur_modification_time = SystemTime::now() - file_mod_time_delta;
        let newest_modification_time = cur_modification_time
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        for path in paths.iter() {
            let path = path.strip_prefix("/").unwrap_or(path);
            rootfs.create_dir_all(path.parent().unwrap()).unwrap();
            rootfs
                .create(path)
                .unwrap()
                .into_std()
                .set_modified(cur_modification_time)
                .unwrap();
            cur_modification_time -= file_mod_time_delta;
        }

        let build_timestamp = determine_build_timestamp(&rootfs, &paths);
        assert!(build_timestamp.is_ok());
        assert_eq!(build_timestamp.unwrap(), Some(newest_modification_time));
    }

    #[test]
    fn determine_build_timestamp_returns_timestamp_of_newest_existing_file() {
        let (_tmp, rootfs) = get_temp_rootfs();

        let paths: Vec<Utf8PathBuf> = [
            "/usr/bin/chunkah",
            "/usr/lib/chunkah/test.file",
            "/usr/share/doc/chunkah/changelog.Debian.gz",
        ]
        .iter()
        .map(Utf8PathBuf::from)
        .collect();

        let file_mod_time_delta = Duration::from_hours(168); // 1 week
        let mut cur_modification_time = SystemTime::now() - file_mod_time_delta;
        let newest_modification_time = (cur_modification_time - file_mod_time_delta)
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        for path in paths.iter() {
            // don't create usr/bin/chunkah
            if path.extension().is_some() {
                let path = path.strip_prefix("/").unwrap_or(path);
                rootfs.create_dir_all(path.parent().unwrap()).unwrap();
                rootfs
                    .create(path)
                    .unwrap()
                    .into_std()
                    .set_modified(cur_modification_time)
                    .unwrap();
            }
            cur_modification_time -= file_mod_time_delta;
        }

        let build_timestamp = determine_build_timestamp(&rootfs, &paths);
        assert!(build_timestamp.is_ok());
        assert_eq!(build_timestamp.unwrap(), Some(newest_modification_time));
    }

    #[test]
    fn test_compute_md5() {
        let tmp = tempfile::tempdir().unwrap();
        let rootfs = Dir::open_ambient_dir(tmp.path(), ambient_authority()).unwrap();

        rootfs.write("hello.txt", "hello world\n").unwrap();
        let digest = compute_md5(&rootfs, Utf8Path::new("/hello.txt")).unwrap();
        assert_eq!(digest, "6f5902ac237024bdd0c176cb93063dc4");

        rootfs.write("empty", "").unwrap();
        let digest = compute_md5(&rootfs, Utf8Path::new("/empty")).unwrap();
        assert_eq!(digest, EMPTY_FILE_MD5SUM);
    }
}
