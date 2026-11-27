use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, Metadata};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Copy,
    InPlace,
}

#[derive(Debug, Deserialize)]
pub struct Rules {
    prefix: String,
    suffix: String,
    start: u64,
    step: u64,
    width: usize,
    keep_extension: bool,
    recursive: bool,
    include_hidden: bool,
    descending: bool,
    pub mode: Mode,
    output_name: String,
}

#[derive(Debug, PartialEq, Eq)]
struct FileStamp {
    device: u64,
    inode: u64,
    modified: i64,
    modified_nanos: i64,
    size: u64,
}

impl FileStamp {
    fn matches_identity(&self, path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|metadata| {
            metadata.is_file() && metadata.dev() == self.device && metadata.ino() == self.inode
        })
    }

    fn from(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            modified: metadata.mtime(),
            modified_nanos: metadata.mtime_nsec(),
            size: metadata.len(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Entry {
    pub source: PathBuf,
    pub target: PathBuf,
    stamp: FileStamp,
}

impl Entry {
    fn verify_source(&self) -> Result<()> {
        let metadata = metadata(&self.source)?;
        if !metadata.is_file() || FileStamp::from(&metadata) != self.stamp {
            return Err(format!(
                "源文件已变化，请重新预览。\n{}",
                self.source.display()
            ));
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    pub entries: Vec<Entry>,
    pub output: Option<PathBuf>,
    directories: BTreeSet<PathBuf>,
    skipped: usize,
}

#[derive(Serialize)]
pub struct Preview {
    rows: Vec<PreviewRow>,
    pub count: usize,
    pub changes: usize,
    skipped: usize,
    output: Option<String>,
    page: usize,
    page_size: usize,
}

#[derive(Serialize)]
struct PreviewRow {
    source: String,
    source_parent: String,
    target: String,
    target_parent: String,
    unchanged: bool,
}

impl Plan {
    pub fn preview(&self, page: usize) -> Preview {
        const PAGE_SIZE: usize = 100;
        let page = page.min(self.entries.len().saturating_sub(1) / PAGE_SIZE);
        let rows = self
            .entries
            .iter()
            .skip(page * PAGE_SIZE)
            .take(PAGE_SIZE)
            .map(|entry| PreviewRow {
                source: display_name(&entry.source),
                source_parent: parent(&entry.source).display().to_string(),
                target: display_name(&entry.target),
                target_parent: parent(&entry.target).display().to_string(),
                unchanged: entry.source == entry.target,
            })
            .collect();
        Preview {
            rows,
            count: self.entries.len(),
            changes: self
                .entries
                .iter()
                .filter(|entry| entry.source != entry.target)
                .count(),
            skipped: self.skipped,
            output: self.output.as_ref().map(|path| path.display().to_string()),
            page,
            page_size: PAGE_SIZE,
        }
    }
}

struct Source {
    path: PathBuf,
    // The selected folder's label and the path of this file's parent within it.
    copy_parent: PathBuf,
    stamp: FileStamp,
}

#[derive(Default)]
struct Scan {
    files: HashMap<PathBuf, Source>,
    directories: BTreeSet<PathBuf>,
    skipped: HashSet<PathBuf>,
}

impl Scan {
    fn add_file(&mut self, path: PathBuf, copy_parent: PathBuf, metadata: &Metadata) {
        self.files.entry(path.clone()).or_insert_with(|| Source {
            stamp: FileStamp::from(metadata),
            path,
            copy_parent,
        });
    }

    fn add_folder(&mut self, path: &Path, label: &Path, rules: &Rules) -> Result<()> {
        let mut pending = vec![(path.to_path_buf(), label.to_path_buf())];
        while let Some((directory, relative)) = pending.pop() {
            self.directories.insert(relative.clone());
            for item in
                fs::read_dir(&directory).map_err(|e| io_error("无法读取文件夹", &directory, e))?
            {
                let item = item.map_err(|e| io_error("无法读取目录条目", &directory, e))?;
                let path = item.path();
                if !rules.include_hidden && item.file_name().as_bytes().starts_with(b".") {
                    self.skipped.insert(path);
                    continue;
                }
                let kind = metadata(&path)?;
                if kind.is_file() {
                    self.add_file(path, relative.clone(), &kind);
                } else if kind.is_dir() {
                    if rules.recursive {
                        pending.push((path, relative.join(item.file_name())));
                    }
                } else {
                    self.skipped.insert(path);
                }
            }
        }
        Ok(())
    }
}

pub fn build_plan(inputs: &[PathBuf], destination: Option<&Path>, rules: &Rules) -> Result<Plan> {
    if rules.step == 0 || rules.width == 0 || rules.width > 20 {
        return Err("步长至少为 1，补零位数须在 1 到 20 之间。".into());
    }
    if inputs.is_empty() {
        return Ok(Plan {
            entries: vec![],
            output: None,
            directories: BTreeSet::new(),
            skipped: 0,
        });
    }
    validate_name(format!("{}{}{}", rules.prefix, rules.start, rules.suffix))?;

    let mut folders = Vec::new();
    let mut explicit_files = Vec::new();
    let mut scan = Scan::default();
    for input in inputs {
        let kind = metadata(input)?;
        if kind.is_dir() {
            folders.push(input.clone());
        } else if kind.is_file() {
            explicit_files.push((input.clone(), kind));
        } else {
            scan.skipped.insert(input.clone());
        }
    }

    folders.sort();
    folders.dedup();
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut used_labels = HashSet::new();
    for folder in &folders {
        if rules.recursive && roots.iter().any(|root| folder.starts_with(root)) {
            continue;
        }
        let fallback = OsStr::new("文件");
        let base = folder.file_name().unwrap_or(fallback);
        let mut label = base.to_os_string();
        let mut index = 2;
        while !used_labels.insert(name_key(&label)) {
            label = OsString::from(format!("{} ({index})", base.to_string_lossy()));
            index += 1;
        }
        scan.add_folder(folder, Path::new(&label), rules)?;
        roots.push(folder.clone());
    }
    for (path, kind) in explicit_files {
        scan.skipped.remove(&path);
        scan.add_file(path, PathBuf::new(), &kind);
    }

    let output = if rules.mode == Mode::Copy && !scan.files.is_empty() {
        validate_name(&rules.output_name)?;
        let default_parent = parent(&inputs[0]);
        let directory = destination.unwrap_or(default_parent);
        let directory =
            fs::canonicalize(directory).map_err(|e| io_error("无法访问输出位置", directory, e))?;
        if !metadata(&directory)?.is_dir() {
            return Err(format!("请选择输出文件夹。\n{}", directory.display()));
        }
        let output = directory.join(&rules.output_name);
        if folders.iter().any(|folder| output.starts_with(folder)) {
            return Err("请选择来源文件夹外的输出位置。".into());
        }
        if exists(&output)? {
            return Err(format!(
                "输出位置已有同名项目，请更换新文件夹名称。\n{}",
                output.display()
            ));
        }
        Some(output)
    } else {
        scan.directories.clear();
        None
    };

    let skipped = scan.skipped.len();
    let mut files: Vec<_> = scan.files.into_values().collect();
    files.sort_by_cached_key(|source| (name_key(file_name(&source.path)), source.path.clone()));
    if rules.descending {
        files.reverse();
    }

    let mut entries = Vec::with_capacity(files.len());
    for (index, source) in files.into_iter().enumerate() {
        let number = rules
            .step
            .checked_mul(index as u64)
            .and_then(|offset| rules.start.checked_add(offset))
            .ok_or("序号超出范围，请减小起始序号或步长。")?;
        let mut name = OsString::from(format!(
            "{}{number:0width$}{}",
            rules.prefix,
            rules.suffix,
            width = rules.width
        ));
        if rules.keep_extension
            && let Some(extension) = source.path.extension()
        {
            name.push(".");
            name.push(extension);
        }
        validate_name(&name)?;
        let target = match &output {
            Some(output) => output.join(source.copy_parent).join(name),
            None => parent(&source.path).join(name),
        };
        entries.push(Entry {
            source: source.path,
            target,
            stamp: source.stamp,
        });
    }

    if let Some(output) = &output {
        let mut occupied = HashSet::new();
        for directory in &scan.directories {
            if !occupied.insert(name_key(directory.as_os_str())) {
                return Err(format!(
                    "来源目录存在可能重名的路径。\n{}",
                    directory.display()
                ));
            }
        }
        for entry in &entries {
            let relative = entry
                .target
                .strip_prefix(output)
                .expect("target is under output");
            if !occupied.insert(name_key(relative.as_os_str())) {
                return Err(format!(
                    "生成名称与输出目录冲突，请调整命名规则。\n{}",
                    entry.target.display()
                ));
            }
        }
    } else {
        check_rename_targets(&entries)?;
    }
    Ok(Plan {
        entries,
        output,
        directories: scan.directories,
        skipped,
    })
}

fn check_rename_targets(entries: &[Entry]) -> Result<()> {
    let mut moving = HashMap::new();
    for entry in entries.iter().filter(|entry| entry.source != entry.target) {
        let key = name_key(entry.source.as_os_str());
        moving
            .entry(key)
            .or_insert_with(Vec::new)
            .push(&entry.stamp);
    }
    for entry in entries.iter().filter(|entry| entry.source != entry.target) {
        match fs::symlink_metadata(&entry.target) {
            Ok(metadata) if metadata.is_file() => {
                let stamp = FileStamp::from(&metadata);
                if moving
                    .get(&name_key(entry.target.as_os_str()))
                    .is_some_and(|stamps| stamps.contains(&&stamp))
                {
                    continue;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(io_error("无法检查目标名称", &entry.target, error)),
            _ => {}
        }
        return Err(format!(
            "目标名称已被占用，请调整命名规则。\n{}",
            entry.target.display()
        ));
    }
    Ok(())
}

pub fn execute(plan: &Plan) -> Result<()> {
    match &plan.output {
        Some(output) => copy_batch(plan, output),
        None => rename_batch(&plan.entries),
    }
}

fn copy_batch(plan: &Plan, output: &Path) -> Result<()> {
    let directory = parent(output);
    let staging = tempfile::Builder::new()
        .prefix(".batch-renamer-")
        .tempdir_in(directory)
        .map_err(|e| io_error("无法创建输出目录", directory, e))?;
    for folder in &plan.directories {
        let path = staging.path().join(folder);
        fs::create_dir_all(&path).map_err(|e| io_error("无法创建文件夹", &path, e))?;
    }
    for entry in &plan.entries {
        let target = staging.path().join(
            entry
                .target
                .strip_prefix(output)
                .expect("target is under output"),
        );
        copy_file(entry, &target)?;
    }
    move_exclusive(staging.path(), output)
        .map_err(|e| io_error("无法保存结果文件夹", output, e))?;
    let _ = staging.keep();
    Ok(())
}

struct Staged<'a> {
    entry: &'a Entry,
    path: PathBuf,
    at_target: bool,
}

fn rename_batch(entries: &[Entry]) -> Result<()> {
    let mut directories = HashMap::new();
    let mut staged = Vec::new();
    let result = (|| {
        for entry in entries.iter().filter(|entry| entry.source != entry.target) {
            entry.verify_source()?;
            let directory = parent(&entry.source);
            let temp = match directories.entry(directory) {
                std::collections::hash_map::Entry::Occupied(slot) => slot.into_mut(),
                std::collections::hash_map::Entry::Vacant(slot) => {
                    let path = tempfile::Builder::new()
                        .prefix(".batch-renamer-")
                        .tempdir_in(directory)
                        .map_err(|e| io_error("无法创建重命名临时目录", directory, e))?;
                    // Recovery must keep any staged original that cannot be moved back.
                    slot.insert(path.keep())
                }
            };
            let path = temp.join(file_name(&entry.source));
            move_exclusive(&entry.source, &path)
                .map_err(|e| io_error("无法移动源文件", &entry.source, e))?;
            staged.push(Staged {
                entry,
                path,
                at_target: false,
            });
        }

        for item in &mut staged {
            move_exclusive(&item.path, &item.entry.target)
                .map_err(|e| io_error("无法改为目标名称", &item.entry.target, e))?;
            item.at_target = true;
        }
        Ok(())
    })();

    let result: Result<()> = result;
    let result = result.map_err(|error| {
        let mut recovery = Vec::new();
        for item in staged.iter_mut().filter(|item| item.at_target) {
            if item.entry.stamp.matches_identity(&item.entry.target)
                && move_exclusive(&item.entry.target, &item.path).is_ok()
            {
                item.at_target = false;
            }
        }
        for item in &staged {
            let current = if item.at_target {
                &item.entry.target
            } else {
                &item.path
            };
            if !item.entry.stamp.matches_identity(current)
                || move_exclusive(current, &item.entry.source).is_err()
            {
                recovery.push(format!(
                    "{} → {}",
                    current.display(),
                    item.entry.source.display()
                ));
            }
        }
        if recovery.is_empty() {
            format!("{error}\n已恢复之前的文件名。")
        } else {
            format!(
                "{error}\n部分文件需手动恢复（当前位置 → 原路径）\n{}",
                recovery.join("\n")
            )
        }
    });
    for directory in directories.values() {
        let _ = fs::remove_dir(directory);
    }
    result
}

pub fn display_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn file_name(path: &Path) -> &OsStr {
    path.file_name().expect("file has a name")
}

fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or(path)
}

fn name_key(name: &OsStr) -> String {
    name.to_string_lossy()
        .nfd()
        .flat_map(char::to_lowercase)
        .collect()
}

fn validate_name(name: impl AsRef<OsStr>) -> Result<()> {
    let name = name.as_ref();
    let bytes = name.as_bytes();
    let display = name.to_string_lossy();
    if bytes.is_empty()
        || bytes == b"."
        || bytes == b".."
        || display
            .chars()
            .any(|ch| ch == '/' || ch == ':' || ch.is_control())
    {
        return Err(format!(
            "名称为空或含有 macOS 文件名不支持的字符。\n{display}"
        ));
    }
    if bytes.len() > 255 {
        return Err(format!(
            "名称过长，请缩短前缀、后缀或文件夹名称。\n{display}"
        ));
    }
    Ok(())
}

fn metadata(path: &Path) -> Result<Metadata> {
    fs::symlink_metadata(path).map_err(|e| io_error("无法访问路径", path, e))
}

fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error("无法检查路径", path, error)),
    }
}

fn io_error(action: &str, path: &Path, error: io::Error) -> String {
    let reason = match error.kind() {
        io::ErrorKind::PermissionDenied => "权限不足".into(),
        io::ErrorKind::NotFound => "路径不存在".into(),
        io::ErrorKind::AlreadyExists => "已有同名项目".into(),
        _ => error.to_string(),
    };
    format!("{action}：{reason}\n{}", path.display())
}

fn path_arg(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

fn move_exclusive(source: &Path, target: &Path) -> io::Result<()> {
    let source = path_arg(source)?;
    let target = path_arg(target)?;
    // Both C strings live through the call. RENAME_EXCL prevents replacement at the kernel boundary.
    let result = unsafe {
        libc::renameatx_np(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn copy_file(entry: &Entry, target: &Path) -> Result<()> {
    let source = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&entry.source)
        .map_err(|e| io_error("无法打开源文件", &entry.source, e))?;
    let check_source = || {
        let metadata = source
            .metadata()
            .map_err(|e| io_error("无法读取源文件信息", &entry.source, e))?;
        if !metadata.is_file() || FileStamp::from(&metadata) != entry.stamp {
            return Err(format!(
                "源文件已变化，请重新预览。\n{}",
                entry.source.display()
            ));
        }
        Ok(())
    };
    check_source()?;
    let destination = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(target)
        .map_err(|e| io_error("无法创建目标副本", &entry.target, e))?;
    let flags = libc::COPYFILE_DATA | libc::COPYFILE_METADATA;
    // The open file handles keep these descriptors valid through the call.
    let result = unsafe {
        libc::fcopyfile(
            source.as_raw_fd(),
            destination.as_raw_fd(),
            std::ptr::null_mut(),
            flags,
        )
    };
    if result != 0 {
        return Err(io_error(
            "无法复制文件",
            &entry.source,
            io::Error::last_os_error(),
        ));
    }
    check_source()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn rules(mode: Mode) -> Rules {
        Rules {
            prefix: "001_".into(),
            suffix: String::new(),
            start: 1,
            step: 1,
            width: 1,
            keep_extension: true,
            recursive: true,
            include_hidden: false,
            descending: false,
            mode,
            output_name: "重命名结果".into(),
        }
    }

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        (temp, root)
    }

    #[test]
    fn copies_nested_files_with_custom_numbers_without_changing_sources() {
        let (_temp, root) = fixture();
        let folder = root.join("资料");
        fs::create_dir_all(folder.join("子目录/空目录")).unwrap();
        fs::write(folder.join("a.txt"), "第一份").unwrap();
        fs::write(folder.join("子目录/b.pdf"), "第二份").unwrap();
        fs::write(folder.join(".DS_Store"), "hidden").unwrap();
        symlink(folder.join("a.txt"), folder.join("链接.txt")).unwrap();

        let mut settings = rules(Mode::Copy);
        settings.start = 8;
        settings.step = 2;
        settings.width = 3;
        settings.suffix = "_成品".into();
        let plan = build_plan(&[folder.clone(), folder.join("a.txt")], None, &settings).unwrap();
        assert_eq!(plan.entries.len(), 2);
        assert_eq!(plan.skipped, 2);
        execute(&plan).unwrap();

        let output = root.join("重命名结果/资料");
        assert_eq!(
            fs::read_to_string(output.join("001_008_成品.txt")).unwrap(),
            "第一份"
        );
        assert_eq!(
            fs::read_to_string(output.join("子目录/001_010_成品.pdf")).unwrap(),
            "第二份"
        );
        assert!(output.join("子目录/空目录").is_dir());
        assert_eq!(fs::read_to_string(folder.join("a.txt")).unwrap(), "第一份");
        assert!(folder.join("子目录/b.pdf").is_file());
    }

    #[test]
    fn renames_in_place_even_when_sources_swap_names() {
        let (_temp, root) = fixture();
        fs::write(root.join("001_1.txt"), "first").unwrap();
        fs::write(root.join("001_2.txt"), "second").unwrap();
        let mut settings = rules(Mode::InPlace);
        settings.descending = true;
        let plan = build_plan(std::slice::from_ref(&root), None, &settings).unwrap();
        execute(&plan).unwrap();

        assert_eq!(
            fs::read_to_string(root.join("001_1.txt")).unwrap(),
            "second"
        );
        assert_eq!(fs::read_to_string(root.join("001_2.txt")).unwrap(), "first");
        assert_eq!(fs::read_dir(root).unwrap().count(), 2);
    }

    #[test]
    fn rolls_back_in_place_if_a_target_is_created_after_preview() {
        let (_temp, root) = fixture();
        let first = root.join("first.txt");
        let second = root.join("second.txt");
        fs::write(&first, "first").unwrap();
        fs::write(&second, "second").unwrap();
        let inputs = [first.clone(), second.clone()];
        let plan = build_plan(&inputs, None, &rules(Mode::InPlace)).unwrap();
        let conflict = root.join("001_2.txt");
        fs::write(&conflict, "keep me").unwrap();

        assert!(build_plan(&inputs, None, &rules(Mode::InPlace)).is_err());
        assert!(execute(&plan).unwrap_err().contains("已恢复"));
        assert_eq!(fs::read_to_string(first).unwrap(), "first");
        assert_eq!(fs::read_to_string(second).unwrap(), "second");
        assert_eq!(fs::read_to_string(conflict).unwrap(), "keep me");
        assert_eq!(fs::read_dir(root).unwrap().count(), 3);
    }

    #[test]
    fn keeps_an_existing_output_folder_intact_if_it_appears_after_preview() {
        let (_temp, root) = fixture();
        let source = root.join("source.txt");
        let target = root.join("重命名结果");
        fs::write(&source, "source").unwrap();
        let plan = build_plan(&[source], None, &rules(Mode::Copy)).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("existing.txt"), "keep me").unwrap();

        assert!(execute(&plan).is_err());
        assert_eq!(
            fs::read_to_string(target.join("existing.txt")).unwrap(),
            "keep me"
        );
        assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
        assert_eq!(fs::read_dir(root).unwrap().count(), 2);
    }
}
