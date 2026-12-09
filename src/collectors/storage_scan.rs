//! 檔案系統用量掃描器（du 語意），供 per-user storage distribution 使用。
//!
//! 這是整個專案**唯一會大量走訪檔案系統**的地方，所以安全與資源上限都寫死在這裡：
//!
//! * **按需執行**，絕不進入取樣迴圈。每秒掃 `/home` 會把伺服器拖垮。
//! * 有 deadline、有 entry 上限、可取消 —— 任何一個觸發就標記為 partial 並停止。
//! * **不跟隨 symlink**（一律 `symlink_metadata`），避免無窮迴圈與越權讀取。
//!   目錄是**以 fd 為錨**走訪的：`lstat` 看到是目錄之後，用 `O_NOFOLLOW|O_DIRECTORY`
//!   開起來、`fstat` 比對同一個 (dev, ino)，之後都經 `/proc/self/fd/N/…` 讀。
//!   路徑在兩次查看之間被使用者換成 symlink（他在自己家目錄裡做得到）也進不去別的樹。
//! * **不跨檔案系統邊界**，避免把整個 NFS 或備份碟算進某個使用者頭上。
//! * hard link 以 `(device, inode)` 去重，跟 `du` 的行為一致。
//! * 用 **已配置區塊** `st_blocks × 512` 而不是 `st_size`，稀疏檔才不會被高估。
//! * 只 `lstat`，**絕不開啟檔案內容** —— socket / device / fifo 開下去會阻塞。
//! * 純 Rust 走訪，不 fork `du`，所以沒有任何指令注入面。
//!
//! 兩種用法共用同一個走訪器、同一條記帳路徑：
//!
//! * [`scan_directory`]：一個目錄的 du（家目錄明細）。
//! * [`scan_by_owner`]：**整顆檔案系統**依檔案擁有者 uid 加總（quota 語意）。
//!   使用者的資料不一定在家目錄 —— 搬到資料碟、家裡只留 symlink 是常態，
//!   而掃描器刻意不跟隨 symlink。照擁有者算才看得到每個人在每顆碟上用了多少，
//!   也不必猜各台機器的目錄慣例。

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// 掃描的資源上限。任何一項觸頂就停止並標記 partial。
#[derive(Debug, Clone, Copy)]
pub struct ScanLimits {
    pub deadline: Duration,
    pub max_entries: u64,
    /// 目錄遞迴深度上限，防止病態結構。
    pub max_depth: usize,
}

impl Default for ScanLimits {
    fn default() -> Self {
        Self {
            deadline: Duration::from_secs(20),
            max_entries: 3_000_000,
            max_depth: 64,
        }
    }
}

/// 掃描為什麼提前結束。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopReason {
    Complete,
    Deadline,
    EntryLimit,
    Cancelled,
}

impl StopReason {
    pub fn is_complete(self) -> bool {
        matches!(self, Self::Complete)
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Deadline => "timed out (partial)",
            Self::EntryLimit => "entry limit (partial)",
            Self::Cancelled => "cancelled (partial)",
        }
    }
}

/// 一次掃描的結果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanResult {
    /// 已配置區塊換算的位元組數（du 語意）
    pub bytes: u64,
    /// 走訪過的項目數（檔案 + 目錄）
    pub entries: u64,
    /// 因權限不足而跳過的項目數
    pub denied: u64,
    pub stop: StopReason,
    pub elapsed_ms: u64,
    /// 第一層子目錄的個別用量，供 drill-down 用
    pub children: Vec<ChildUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChildUsage {
    pub name: String,
    pub bytes: u64,
    pub entries: u64,
}

/// 可取消的旗標。UI 按 Esc 時設起來。
#[derive(Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

struct Walker<'a> {
    limits: ScanLimits,
    cancel: &'a Cancel,
    started: Instant,
    /// hard link 去重：同一個 (dev, ino) 只計一次，與 du 行為一致
    seen_inodes: HashSet<(u64, u64)>,
    /// 起始目錄所在的檔案系統。不同 dev 就是跨越了 mount point，停止遞迴。
    root_dev: u64,
    entries: u64,
    denied: u64,
    stop: StopReason,
    /// 依擁有者 uid 記帳。只有全碟掃描會開；家目錄掃描是 `None`，零成本。
    owners: Option<HashMap<u32, OwnerUsage>>,
    /// 用量落在哪個資料夾。跟 `owners` 一樣只有全碟掃描會開。
    places: Option<Places>,
}

/// 一個人的用量落在哪裡：User Storage 按 Enter 看到的那份清單。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    /// 絕對路徑。控制字元已換成 `?`（名字是使用者自己取的）
    pub path: String,
    /// `true`：直接放在 `path` 這一層的檔案（加上這個目錄本身），不含子目錄
    pub loose: bool,
    pub bytes: u64,
    pub entries: u64,
}

/// 地點記帳的上限。病態的目錄樹（家目錄底下直接開一百萬個資料夾）不能把
/// root 的 helper 撐爆；超過的不再開新格子，那部分用量仍在總量裡，
/// UI 會顯示成「其餘」。
const MAX_PLACES: usize = 200_000;

/// 全碟掃描時順便記「用量在哪個資料夾」。
///
/// 單位是每個人的**地盤**底下第一層：沿著路徑往下，第一個屬於他的目錄是地盤
/// （`/home/carol`、`/mnt/data/users/carol`、`/mnt/data/shared/某專案`），
/// 地盤裡的第一層子目錄各自一格（`~/anaconda3`、`…/carol/yolov7`），
/// 直接放在地盤裡的檔案併成一格。不在任何地盤裡的檔案（`/tmp/x.bin`）
/// 併到它所在的目錄。這樣不必知道各台機器怎麼擺資料，也不用跟隨 symlink。
struct Places {
    /// 目前走訪路徑上的每一層目錄，`[0]` 是掛載點
    frames: Vec<Frame>,
    next_id: u64,
    buckets: HashMap<PlaceKey, Place>,
}

struct Frame {
    id: u64,
    uid: u32,
    name: std::ffi::OsString,
    /// 這一層裡最近一次查的「uid → 路徑上第一個屬於他的目錄」。上面幾層在這層
    /// 活著的時候不會變，同一層的檔案又幾乎都是同一個人的，所以快取一筆就夠
    first_owned: Option<(u32, Option<usize>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct PlaceKey {
    uid: u32,
    frame: u64,
    loose: bool,
}

impl Places {
    fn new(root: &Path, uid: u32) -> Self {
        Self {
            frames: vec![Frame {
                id: 0,
                uid,
                name: root.as_os_str().to_owned(),
                first_owned: None,
            }],
            next_id: 0,
            buckets: HashMap::new(),
        }
    }

    fn first_owned(&mut self, uid: u32) -> Option<usize> {
        let top = self.frames.len() - 1;
        if let Some((u, i)) = self.frames[top].first_owned {
            if u == uid {
                return i;
            }
        }
        let i = self.frames.iter().position(|f| f.uid == uid);
        self.frames[top].first_owned = Some((uid, i));
        i
    }

    /// `frames[..=upto]` 接起來（再接上 `extra`）的絕對路徑。
    fn path(&self, upto: usize, extra: Option<&std::ffi::OsStr>) -> String {
        let mut s = self.frames[0].name.to_string_lossy().into_owned();
        for name in self.frames[1..=upto]
            .iter()
            .map(|f| f.name.as_os_str())
            .chain(extra)
        {
            if !s.ends_with('/') {
                s.push('/');
            }
            s.push_str(&name.to_string_lossy());
        }
        s.chars()
            .map(|c| if c.is_control() { '?' } else { c })
            .collect()
    }

    /// 記一個項目。`child` 是這個項目本身（目錄的話，它剛被走完、已經離開堆疊）。
    fn record(&mut self, uid: u32, bytes: u64, child: Option<&Frame>) {
        let here = self.frames.len() - 1;
        let (frame, loose, upto, extra) = match (self.first_owned(uid), child) {
            // 在他的地盤深處：算到地盤底下第一層那個資料夾
            (Some(i), _) if i < here => (self.frames[i + 1].id, false, i + 1, None),
            // 直接放在地盤裡的子目錄：自己一格
            (Some(_), Some(c)) => (c.id, false, here, Some(c.name.as_os_str())),
            // 直接放在地盤裡的檔案：併成「這一層的檔案」
            (Some(i), None) => (self.frames[i].id, true, i, None),
            // 路徑上沒有他的目錄、本身是目錄：它就是新地盤，目錄本身記在它的「這一層」
            (None, Some(c)) => (c.id, true, here, Some(c.name.as_os_str())),
            // 散落在別人目錄裡的檔案（/tmp/x）：併到所在的目錄
            (None, None) => (self.frames[here].id, true, here, None),
        };
        let key = PlaceKey { uid, frame, loose };
        if let Some(p) = self.buckets.get_mut(&key) {
            p.bytes += bytes;
            p.entries += 1;
        } else if self.buckets.len() < MAX_PLACES {
            let path = self.path(upto, extra);
            self.buckets.insert(
                key,
                Place {
                    path,
                    loose,
                    bytes,
                    entries: 1,
                },
            );
        }
    }

    /// 每個 uid 留用量最大的 `k` 個地點。
    fn into_top(self, k: usize) -> HashMap<u32, Vec<Place>> {
        let mut by: HashMap<u32, Vec<Place>> = HashMap::new();
        for (key, p) in self.buckets {
            by.entry(key.uid).or_default().push(p);
        }
        for v in by.values_mut() {
            v.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
            v.truncate(k);
        }
        by
    }
}

impl Walker<'_> {
    /// 進入一個子目錄（只有開了地點記帳才需要記路徑）。
    fn enter(&mut self, entry: &std::fs::DirEntry, uid: u32) {
        if let Some(p) = &mut self.places {
            p.next_id += 1;
            p.frames.push(Frame {
                id: p.next_id,
                uid,
                name: entry.file_name(),
                first_owned: None,
            });
        }
    }

    fn leave(&mut self) -> Option<Frame> {
        self.places.as_mut().and_then(|p| p.frames.pop())
    }

    fn place(&mut self, md: &std::fs::Metadata, bytes: u64, child: Option<&Frame>) {
        if let Some(p) = &mut self.places {
            p.record(md.uid(), bytes, child);
        }
    }

    /// 記下一個項目佔的空間。**所有計入總量的地方都走這裡**，
    /// 擁有者統計才不會跟總量對不上。
    fn charge(&mut self, md: &std::fs::Metadata) -> u64 {
        let b = blocks_bytes(md);
        if let Some(owners) = &mut self.owners {
            let e = owners.entry(md.uid()).or_default();
            e.bytes += b;
            e.entries += 1;
        }
        b
    }

    fn budget_exhausted(&mut self) -> bool {
        if self.cancel.is_cancelled() {
            self.stop = StopReason::Cancelled;
            return true;
        }
        if self.entries >= self.limits.max_entries {
            self.stop = StopReason::EntryLimit;
            return true;
        }
        // 每 4096 個項目才看一次時鐘，避免 clock_gettime 成為瓶頸
        if self.entries.is_multiple_of(4096) && self.started.elapsed() > self.limits.deadline {
            self.stop = StopReason::Deadline;
            return true;
        }
        false
    }

    fn walk(&mut self, dir: &Path, expect: (u64, u64), depth: usize) -> u64 {
        if depth > self.limits.max_depth || self.budget_exhausted() {
            return 0;
        }
        let handle = match open_dir_checked(dir, expect) {
            Ok(h) => h,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::PermissionDenied {
                    self.denied += 1;
                }
                return 0;
            }
        };
        let iter = match std::fs::read_dir(fd_path(&handle)) {
            Ok(i) => i,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::PermissionDenied {
                    self.denied += 1;
                }
                return 0;
            }
        };
        let mut total = 0u64;
        for entry in iter {
            if self.budget_exhausted() {
                break;
            }
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            // symlink_metadata：**不跟隨 symlink**。跟隨會導致無窮迴圈，
            // 也會讓一個指向 /etc 的連結被算進使用者的用量裡。
            let md = match std::fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::PermissionDenied {
                        self.denied += 1;
                    }
                    // 檔案在 readdir 與 lstat 之間被刪掉是正常情況
                    continue;
                }
            };
            self.entries += 1;

            if md.is_dir() {
                // 不跨檔案系統邊界
                if md.dev() != self.root_dev {
                    continue;
                }
                self.enter(&entry, md.uid());
                total += self.walk(&path, (md.dev(), md.ino()), depth + 1);
                let child = self.leave();
                let b = self.charge(&md);
                self.place(&md, b, child.as_ref());
                total += b;
            } else {
                // symlink / socket / fifo / device：只算它自己的 inode 大小，
                // 絕不開啟內容（開 fifo 會直接阻塞住整個掃描）。
                if md.nlink() > 1 {
                    // hard link 只計一次
                    if !self.seen_inodes.insert((md.dev(), md.ino())) {
                        continue;
                    }
                }
                let b = self.charge(&md);
                self.place(&md, b, None);
                total += b;
            }
        }
        total
    }
}

/// 開一個目錄當錨：`O_NOFOLLOW | O_DIRECTORY`，開完 `fstat` 比對 `lstat` 當時看到的
/// (dev, ino)。路徑在 `lstat` 與 `open` 之間被換成 symlink（或換成另一個目錄）
/// 就在這裡擋下 —— 不是靠「檢查得夠快」，是靠開到的東西必須就是檢查過的那個。
fn open_dir_checked(path: &Path, expect: (u64, u64)) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(path)?;
    let md = f.metadata()?;
    if (md.dev(), md.ino()) != expect {
        return Err(std::io::Error::other("目錄在檢查與開啟之間被換掉了"));
    }
    Ok(f)
}

/// 經由已開的 fd 定址：之後的 `read_dir` / `lstat` 都走這條，跟路徑名再無關係。
fn fd_path(f: &std::fs::File) -> std::path::PathBuf {
    use std::os::unix::io::AsRawFd;
    std::path::PathBuf::from(format!("/proc/self/fd/{}", f.as_raw_fd()))
}

/// `st_blocks` 一律以 512 位元組為單位（POSIX 規定，與檔案系統的區塊大小無關）。
fn blocks_bytes(md: &std::fs::Metadata) -> u64 {
    md.blocks().saturating_mul(512)
}

/// 掃描一個目錄，回傳 du 語意的用量與第一層子目錄明細。
///
/// `root` 由呼叫端決定，且**永遠不該來自使用者輸入** ——
/// 特權 helper 是從 password database 查出家目錄，不接受路徑參數。
pub fn scan_directory(root: &Path, limits: ScanLimits, cancel: &Cancel) -> ScanResult {
    let started = Instant::now();
    let root_md = match std::fs::symlink_metadata(root) {
        Ok(m) => m,
        Err(_) => {
            return ScanResult {
                bytes: 0,
                entries: 0,
                denied: 1,
                stop: StopReason::Complete,
                elapsed_ms: 0,
                children: Vec::new(),
            }
        }
    };
    let mut w = Walker {
        limits,
        cancel,
        started,
        seen_inodes: HashSet::new(),
        root_dev: root_md.dev(),
        entries: 0,
        denied: 0,
        stop: StopReason::Complete,
        owners: None,
        places: None,
    };

    // 先個別掃第一層子目錄，這樣才能提供 drill-down 明細
    let mut children = Vec::new();
    let mut total = w.charge(&root_md);
    let mut loose_files = 0u64;

    // handle 要活到整個迴圈結束：entry.path() 都是 /proc/self/fd/<handle>/… 這種路徑
    let root_handle = open_dir_checked(root, (root_md.dev(), root_md.ino()));
    match root_handle
        .as_ref()
        .map_err(|e| std::io::Error::new(e.kind(), e.to_string()))
        .and_then(|h| std::fs::read_dir(fd_path(h)))
    {
        Ok(iter) => {
            for entry in iter {
                if w.budget_exhausted() {
                    break;
                }
                let Ok(entry) = entry else { continue };
                let path = entry.path();
                let Ok(md) = std::fs::symlink_metadata(&path) else {
                    w.denied += 1;
                    continue;
                };
                w.entries += 1;
                if md.is_dir() && md.dev() == w.root_dev {
                    let before = w.entries;
                    let sub = w.walk(&path, (md.dev(), md.ino()), 1) + w.charge(&md);
                    total += sub;
                    children.push(ChildUsage {
                        name: entry.file_name().to_string_lossy().into_owned(),
                        bytes: sub,
                        entries: w.entries - before,
                    });
                } else if !md.is_dir() {
                    if md.nlink() > 1 && !w.seen_inodes.insert((md.dev(), md.ino())) {
                        continue;
                    }
                    let b = w.charge(&md);
                    total += b;
                    loose_files += b;
                }
            }
        }
        Err(e) => {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                w.denied += 1;
            }
        }
    }

    if loose_files > 0 {
        children.push(ChildUsage {
            name: "(files)".into(),
            bytes: loose_files,
            entries: 0,
        });
    }
    children.sort_by_key(|c| std::cmp::Reverse(c.bytes));
    children.truncate(24);

    ScanResult {
        bytes: total,
        entries: w.entries,
        denied: w.denied,
        stop: w.stop,
        elapsed_ms: started.elapsed().as_millis() as u64,
        children,
    }
}

/// 使用者的家目錄用量。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserUsage {
    pub user: String,
    pub uid: u32,
    pub home: String,
    pub result: ScanResult,
}

/// 某個 uid 在一顆檔案系統上的用量。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerUsage {
    pub bytes: u64,
    pub entries: u64,
}

/// 整顆檔案系統依擁有者加總的結果。`owners` 的總和就是 `bytes`。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwnerScan {
    pub bytes: u64,
    pub entries: u64,
    pub denied: u64,
    pub stop: StopReason,
    pub elapsed_ms: u64,
    pub owners: HashMap<u32, OwnerUsage>,
    /// 每個 uid 用量最大的幾個地點（見 [`Place`]），由大到小
    pub places: HashMap<u32, Vec<Place>>,
}

/// 每個人在每顆碟上回報幾個地點。再多畫面也放不下，其餘的 UI 顯示成「其餘」。
pub const PLACES_PER_OWNER: usize = 40;

/// 整顆檔案系統依檔案擁有者 uid 加總（quota 語意）。
///
/// `root` 必須是掛載點本身，`expect_dev` 是掛載表給的 major:minor：
/// 開到的東西對不上就不掃 —— 掛載點在列出與開啟之間被卸載、或被疊掛遮住，
/// 掃下去就是在算別顆碟。路徑一樣**永遠不該來自使用者輸入**：
/// 特權 helper 是從核心的掛載表取得，不接受參數。
pub fn scan_by_owner(
    root: &Path,
    expect_dev: (u32, u32),
    limits: ScanLimits,
    cancel: &Cancel,
) -> std::io::Result<OwnerScan> {
    let started = Instant::now();
    let root_md = std::fs::symlink_metadata(root)?;
    if !root_md.is_dir() || crate::collectors::disk::split_dev(root_md.dev()) != expect_dev {
        return Err(std::io::Error::other("掛載點跟掛載表對不上"));
    }
    let mut w = Walker {
        limits,
        cancel,
        started,
        seen_inodes: HashSet::new(),
        root_dev: root_md.dev(),
        entries: 0,
        denied: 0,
        stop: StopReason::Complete,
        owners: Some(HashMap::new()),
        places: Some(Places::new(root, root_md.uid())),
    };
    let mut total = w.charge(&root_md);
    w.place(&root_md, total, None);
    total += w.walk(root, (root_md.dev(), root_md.ino()), 0);
    Ok(OwnerScan {
        bytes: total,
        entries: w.entries,
        denied: w.denied,
        stop: w.stop,
        elapsed_ms: started.elapsed().as_millis() as u64,
        owners: w.owners.unwrap_or_default(),
        places: w
            .places
            .map(|p| p.into_top(PLACES_PER_OWNER))
            .unwrap_or_default(),
    })
}

/// 全碟掃描的一個目標。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsTarget {
    pub mount_point: String,
    pub device: String,
    pub fs_type: String,
    pub dev: (u32, u32),
}

/// 哪些檔案系統要做全碟掃描。
///
/// * 跟 Storage 頁同一套「實體檔案系統」定義（`/dev/` 開頭、不是虛擬 fs）——
///   網路檔案系統自然排除，root 走訪 NFS 又慢又常被 root squash。
/// * 只掃整顆（mountinfo 的 root 是 `/`）；bind mount 是同一顆碟的一角，掃了會重複。
/// * 同一顆（同 major:minor）掛在兩處只掃一次。
/// * **不掃 `fuse` / `fuse.*`**：那是一般使用者自己掛得起來的，`fsname` 還能自稱
///   `/dev/…`。root 的 lstat 會落到他的 daemon 手上，對方不回就整個卡住，
///   deadline 也救不了（卡在單一 syscall 裡）。`fuseblk` 要區塊裝置的權限才掛得起來，保留。
pub fn scannable_filesystems(mounts: &[crate::collectors::disk::MountInfo]) -> Vec<FsTarget> {
    let mut seen = HashSet::new();
    mounts
        .iter()
        .filter(|m| m.root == "/")
        .filter(|m| crate::collectors::disk::is_real_filesystem(&m.entry()))
        .filter(|m| m.fs_type != "fuse" && !m.fs_type.starts_with("fuse."))
        .filter(|m| seen.insert(m.dev))
        .map(|m| FsTarget {
            mount_point: m.mount_point.clone(),
            device: m.device.clone(),
            fs_type: m.fs_type.clone(),
            dev: m.dev,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn write(p: &Path, bytes: usize) {
        fs::write(p, vec![b'x'; bytes]).unwrap();
    }

    #[test]
    fn counts_nested_files() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join("a/b")).unwrap();
        write(&t.path().join("a/b/f1"), 8192);
        write(&t.path().join("a/f2"), 4096);
        let r = scan_directory(t.path(), ScanLimits::default(), &Cancel::new());
        assert!(
            r.bytes >= 12288,
            "應至少涵蓋兩個檔案的區塊，得到 {}",
            r.bytes
        );
        assert!(r.stop.is_complete());
        assert_eq!(r.denied, 0);
    }

    #[test]
    fn uses_allocated_blocks_so_sparse_files_are_not_overcounted() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("sparse");
        let f = fs::File::create(&p).unwrap();
        // 宣告 1 GB 但完全不配置區塊
        f.set_len(1024 * 1024 * 1024).unwrap();
        drop(f);
        let r = scan_directory(t.path(), ScanLimits::default(), &Cancel::new());
        assert!(
            r.bytes < 10 * 1024 * 1024,
            "稀疏檔應以已配置區塊計算，不是 st_size；得到 {} bytes",
            r.bytes
        );
    }

    #[test]
    fn deduplicates_hard_links_like_du() {
        let t = tempfile::tempdir().unwrap();
        write(&t.path().join("orig"), 65536);
        let single = scan_directory(t.path(), ScanLimits::default(), &Cancel::new()).bytes;
        fs::hard_link(t.path().join("orig"), t.path().join("link1")).unwrap();
        fs::hard_link(t.path().join("orig"), t.path().join("link2")).unwrap();
        let with_links = scan_directory(t.path(), ScanLimits::default(), &Cancel::new()).bytes;
        assert_eq!(with_links, single, "hard link 不可重複計算（du 語意）");
    }

    #[test]
    fn does_not_follow_symlinks() {
        let t = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write(&outside.path().join("big"), 1024 * 1024);
        symlink(outside.path(), t.path().join("escape")).unwrap();
        let r = scan_directory(t.path(), ScanLimits::default(), &Cancel::new());
        assert!(
            r.bytes < 512 * 1024,
            "跟隨 symlink 會把外部資料算進來，也會導致無窮迴圈；得到 {} bytes",
            r.bytes
        );
    }

    #[test]
    fn a_directory_swapped_for_a_symlink_after_lstat_is_not_entered() {
        // lstat 說是目錄、開的時候已經是 symlink（使用者在自己家目錄裡做得到）：
        // O_NOFOLLOW 直接失敗；換成另一個目錄則 (dev, ino) 對不上。
        use std::os::unix::fs::MetadataExt;
        let t = tempfile::tempdir().unwrap();
        let real = t.path().join("real");
        let other = t.path().join("other");
        fs::create_dir_all(&real).unwrap();
        fs::create_dir_all(&other).unwrap();
        let rm = fs::symlink_metadata(&real).unwrap();
        assert!(open_dir_checked(&real, (rm.dev(), rm.ino())).is_ok());
        let link = t.path().join("link");
        symlink(&other, &link).unwrap();
        assert!(
            open_dir_checked(&link, (rm.dev(), rm.ino())).is_err(),
            "symlink 不能開"
        );
        let om = fs::symlink_metadata(&other).unwrap();
        assert!(
            open_dir_checked(&real, (om.dev(), om.ino())).is_err(),
            "換成別的目錄要被擋"
        );
        // 經 fd 讀到的內容跟直接讀一樣
        write(&real.join("f"), 4096);
        let h = open_dir_checked(&real, (rm.dev(), rm.ino())).unwrap();
        let names: Vec<_> = fs::read_dir(fd_path(&h))
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("f")]);
    }

    #[test]
    fn symlink_loop_terminates() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir(t.path().join("d")).unwrap();
        symlink(t.path(), t.path().join("d/loop")).unwrap();
        // 不跟隨 symlink 的話這裡必須立刻結束
        let r = scan_directory(t.path(), ScanLimits::default(), &Cancel::new());
        assert!(r.stop.is_complete(), "symlink 迴圈不該耗盡預算");
    }

    #[test]
    fn respects_entry_limit_and_marks_partial() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..200 {
            write(&t.path().join(format!("f{i}")), 16);
        }
        let limits = ScanLimits {
            max_entries: 20,
            ..Default::default()
        };
        let r = scan_directory(t.path(), limits, &Cancel::new());
        assert_eq!(r.stop, StopReason::EntryLimit);
        assert!(
            !r.stop.is_complete(),
            "超出上限必須標記為 partial，不能假裝掃完了"
        );
    }

    #[test]
    fn respects_cancellation() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..100 {
            write(&t.path().join(format!("f{i}")), 16);
        }
        let c = Cancel::new();
        c.cancel();
        let r = scan_directory(t.path(), ScanLimits::default(), &c);
        assert_eq!(r.stop, StopReason::Cancelled);
    }

    #[test]
    fn respects_deadline() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..50 {
            let d = t.path().join(format!("d{i}"));
            fs::create_dir(&d).unwrap();
            for j in 0..200 {
                write(&d.join(format!("f{j}")), 8);
            }
        }
        let limits = ScanLimits {
            deadline: Duration::from_nanos(1),
            ..Default::default()
        };
        let r = scan_directory(t.path(), limits, &Cancel::new());
        assert!(!r.stop.is_complete(), "已逾時就必須標記 partial");
    }

    #[test]
    fn respects_max_depth() {
        let t = tempfile::tempdir().unwrap();
        let mut p = t.path().to_path_buf();
        for i in 0..30 {
            p = p.join(format!("d{i}"));
        }
        fs::create_dir_all(&p).unwrap();
        write(&p.join("deep"), 4096);
        let limits = ScanLimits {
            max_depth: 3,
            ..Default::default()
        };
        let r = scan_directory(t.path(), limits, &Cancel::new());
        // 沒有 panic、沒有無窮遞迴就算通過
        assert!(r.entries > 0);
    }

    #[test]
    fn reports_children_sorted_by_size() {
        let t = tempfile::tempdir().unwrap();
        for (name, size) in [("small", 4096), ("big", 262144), ("mid", 65536)] {
            let d = t.path().join(name);
            fs::create_dir(&d).unwrap();
            write(&d.join("f"), size);
        }
        let r = scan_directory(t.path(), ScanLimits::default(), &Cancel::new());
        let names: Vec<&str> = r.children.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names.first(), Some(&"big"), "子目錄應依用量由大到小排序");
        assert!(names.contains(&"small"));
    }

    #[test]
    fn missing_root_returns_empty_not_panic() {
        let r = scan_directory(
            Path::new("/nonexistent/path/for/test"),
            ScanLimits::default(),
            &Cancel::new(),
        );
        assert_eq!(r.bytes, 0);
        assert_eq!(r.denied, 1);
    }

    #[test]
    fn permission_denied_is_counted_not_fatal() {
        let t = tempfile::tempdir().unwrap();
        let locked = t.path().join("locked");
        fs::create_dir(&locked).unwrap();
        write(&locked.join("secret"), 4096);
        // 移除自己的讀取權限（root 執行測試時無效，所以有條件斷言）
        let mut perms = fs::metadata(&locked).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o000);
        fs::set_permissions(&locked, perms).unwrap();
        let r = scan_directory(t.path(), ScanLimits::default(), &Cancel::new());
        if unsafe { libc::geteuid() } != 0 {
            assert!(r.denied > 0, "無權限的目錄應被計數而不是中斷掃描");
        }
        assert!(r.stop.is_complete(), "權限不足不是致命錯誤");
        // 還原權限讓 tempdir 能清乾淨
        let mut perms = fs::metadata(&locked).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        let _ = fs::set_permissions(&locked, perms);
    }

    fn owner_scan(root: &Path) -> std::io::Result<OwnerScan> {
        let dev = crate::collectors::disk::split_dev(fs::metadata(root).unwrap().dev());
        scan_by_owner(root, dev, ScanLimits::default(), &Cancel::new())
    }

    #[test]
    fn owner_scan_attributes_every_byte_to_an_owner() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join("a/b")).unwrap();
        write(&t.path().join("a/b/f1"), 8192);
        write(&t.path().join("f2"), 65536);
        let r = owner_scan(t.path()).unwrap();
        let me = unsafe { libc::geteuid() };
        let sum: u64 = r.owners.values().map(|o| o.bytes).sum();
        assert_eq!(sum, r.bytes, "各擁有者加起來必須等於總量");
        assert_eq!(r.owners[&me].bytes, r.bytes, "全部都是我建的");
        assert!(r.bytes >= 8192 + 65536);
        assert!(r.stop.is_complete());
    }

    #[test]
    fn owner_scan_and_directory_scan_agree_on_the_total() {
        // 同一個走訪器、同一條記帳路徑：兩種掃法對同一棵樹的總量必須一樣
        let t = tempfile::tempdir().unwrap();
        for d in ["x", "y/z"] {
            fs::create_dir_all(t.path().join(d)).unwrap();
            write(&t.path().join(d).join("f"), 12345);
        }
        write(&t.path().join("orig"), 40000);
        fs::hard_link(t.path().join("orig"), t.path().join("x/link")).unwrap();
        let by_dir = scan_directory(t.path(), ScanLimits::default(), &Cancel::new()).bytes;
        let by_owner = owner_scan(t.path()).unwrap().bytes;
        assert_eq!(by_owner, by_dir, "hard link 一樣只能算一次");
    }

    #[test]
    fn owner_scan_refuses_a_root_that_is_not_the_expected_filesystem() {
        let t = tempfile::tempdir().unwrap();
        let wrong = (12345, 678);
        let r = scan_by_owner(t.path(), wrong, ScanLimits::default(), &Cancel::new());
        assert!(r.is_err(), "major:minor 對不上就不能掃");
        // symlink 指向的目錄也不算：lstat 看到的是 symlink 不是目錄
        let link = t.path().join("link");
        symlink(t.path(), &link).unwrap();
        let dev = crate::collectors::disk::split_dev(fs::metadata(t.path()).unwrap().dev());
        assert!(scan_by_owner(&link, dev, ScanLimits::default(), &Cancel::new()).is_err());
    }

    #[test]
    fn owner_scan_does_not_follow_symlinks_out_of_the_tree() {
        let t = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write(&outside.path().join("big"), 1024 * 1024);
        symlink(outside.path(), t.path().join("data")).unwrap();
        let r = owner_scan(t.path()).unwrap();
        assert!(r.bytes < 512 * 1024, "得到 {} bytes", r.bytes);
    }

    #[test]
    fn owner_scan_says_which_folders_hold_the_bytes() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join("big/deep/er")).unwrap();
        fs::create_dir(t.path().join("small")).unwrap();
        fs::create_dir(t.path().join("bad\x1b[31mname")).unwrap();
        write(&t.path().join("big/deep/er/f"), 262144);
        write(&t.path().join("small/f"), 8192);
        write(&t.path().join("loose"), 65536);
        let r = owner_scan(t.path()).unwrap();
        let me = unsafe { libc::geteuid() };
        let places = &r.places[&me];
        let root = t.path().to_string_lossy();
        assert_eq!(places[0].path, format!("{root}/big"), "最大的在最前面");
        assert!(!places[0].loose);
        assert!(places[0].bytes >= 262144, "深處的檔案算到第一層資料夾");
        let loose = places.iter().find(|p| p.loose).unwrap();
        assert_eq!(loose.path, root, "直接放的檔案併成這一層");
        assert!(places
            .iter()
            .any(|p| p.path == format!("{root}/bad?[31mname")));
        let sum: u64 = places.iter().map(|p| p.bytes).sum();
        assert_eq!(sum, r.owners[&me].bytes, "地點加起來等於這個人的總量");
    }

    /// 用合成的路徑堆疊測地盤判斷 —— 一般使用者 chown 不了，造不出別人的檔。
    fn places_at(stack: &[(&str, u32)]) -> Places {
        let mut p = Places::new(Path::new(stack[0].0), stack[0].1);
        for (name, uid) in &stack[1..] {
            p.next_id += 1;
            p.frames.push(Frame {
                id: p.next_id,
                uid: *uid,
                name: (*name).into(),
                first_owned: None,
            });
        }
        p
    }

    fn only_place(p: Places, uid: u32) -> Place {
        let mut top = p.into_top(10);
        let mut v = top.remove(&uid).unwrap();
        assert_eq!(v.len(), 1);
        v.remove(0)
    }

    #[test]
    fn a_users_bytes_land_on_the_first_folder_inside_their_territory() {
        // /home/carol/anaconda3/pkgs/… → ~/anaconda3
        let mut p = places_at(&[
            ("/", 0),
            ("home", 0),
            ("carol", 1002),
            ("anaconda3", 1002),
            ("pkgs", 1002),
        ]);
        p.record(1002, 100, None);
        let got = only_place(p, 1002);
        assert_eq!(
            got.path, "/home/carol/anaconda3",
            "根目錄是 / 也不能變成 //home"
        );
        assert!(!got.loose);

        // 資料碟：/mnt/data/users/carol/yolov7/runs/… → …/carol/yolov7
        let mut p = places_at(&[
            ("/mnt/data", 0),
            ("users", 0),
            ("carol", 1002),
            ("yolov7", 1002),
            ("runs", 1002),
        ]);
        p.record(1002, 100, None);
        assert_eq!(only_place(p, 1002).path, "/mnt/data/users/carol/yolov7");

        // 他家目錄裡一個 root 建的資料夾，裡面又是他的檔：還是算在他地盤的第一層
        let mut p = places_at(&[
            ("/", 0),
            ("home", 0),
            ("carol", 1002),
            ("x", 0),
            ("y", 1002),
        ]);
        p.record(1002, 100, None);
        assert_eq!(only_place(p, 1002).path, "/home/carol/x");
    }

    #[test]
    fn files_outside_any_territory_are_grouped_by_their_folder() {
        // /tmp/big.bin：/tmp 不是他的 → 記成「/tmp 這一層的檔案」
        let mut p = places_at(&[("/", 0), ("tmp", 0)]);
        p.record(1002, 100, None);
        let got = only_place(p, 1002);
        assert_eq!(got.path, "/tmp");
        assert!(got.loose);

        // /mnt/data/shared/proj 是他開的：proj 自己成為地盤，目錄本身記在 proj 這一層
        let mut p = places_at(&[("/mnt/data", 0), ("shared", 0)]);
        let proj = Frame {
            id: 99,
            uid: 1002,
            name: "proj".into(),
            first_owned: None,
        };
        p.record(1002, 4096, Some(&proj));
        let got = only_place(p, 1002);
        assert_eq!(got.path, "/mnt/data/shared/proj");
        assert!(got.loose);
        // 而 proj 裡面的東西算到 proj 的第一層
        let mut p = places_at(&[
            ("/mnt/data", 0),
            ("shared", 0),
            ("proj", 1002),
            ("ckpt", 1002),
        ]);
        p.record(1002, 100, None);
        assert_eq!(only_place(p, 1002).path, "/mnt/data/shared/proj/ckpt");
    }

    #[test]
    fn places_stop_growing_at_the_cap_but_existing_ones_keep_counting() {
        let mut p = places_at(&[("/", 0), ("tmp", 0)]);
        for i in 0..(MAX_PLACES as u64 + 10) {
            p.next_id += 1;
            let f = Frame {
                id: p.next_id,
                uid: 1002,
                name: format!("d{i}").into(),
                first_owned: None,
            };
            p.record(1002, 1, Some(&f));
        }
        assert_eq!(p.buckets.len(), MAX_PLACES, "不能無限長");
        p.record(1002, 5, None);
        assert_eq!(p.buckets.len(), MAX_PLACES);
    }

    #[test]
    fn picks_whole_real_filesystems_once_each() {
        use crate::collectors::disk::parse_mountinfo;
        let m = parse_mountinfo(
            "29 1 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n\
             30 29 259:1 / /boot/efi rw - vfat /dev/nvme0n1p1 rw\n\
             612 29 259:2 /usr/share/hunspell /var/snap/x/host-hunspell ro - ext4 /dev/nvme0n1p2 rw\n\
             95 29 8:1 / /mnt/data rw - ext4 /dev/sda1 rw\n\
             96 29 8:1 / /srv/data-again rw - ext4 /dev/sda1 rw\n\
             97 29 0:50 / /home/eve/fake rw,nosuid - fuse.evilfs /dev/sda1 rw\n\
             98 29 0:51 / /mnt/win rw - fuseblk /dev/sdd1 rw\n\
             99 29 0:52 / /mnt/nas rw - nfs4 nas:/export rw\n\
             24 29 0:22 / /proc rw - proc proc rw\n\
             25 29 0:23 / /run rw - tmpfs tmpfs rw\n",
        );
        let picked: Vec<String> = scannable_filesystems(&m)
            .into_iter()
            .map(|t| t.mount_point)
            .collect();
        assert_eq!(
            picked,
            ["/", "/boot/efi", "/mnt/data", "/mnt/win"],
            "bind mount、同一顆掛兩次、使用者 FUSE、NFS、虛擬 fs 都不掃"
        );
    }

    #[test]
    fn does_not_open_fifos() {
        let t = tempfile::tempdir().unwrap();
        let fifo = t.path().join("pipe");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // 建立一個沒有寫入端的 FIFO：如果掃描器去 open 它就會永遠卡住
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
        let r = scan_directory(t.path(), ScanLimits::default(), &Cancel::new());
        assert!(r.stop.is_complete(), "掃描器絕不可開啟 FIFO 內容");
        assert!(r.entries >= 1);
    }
}
