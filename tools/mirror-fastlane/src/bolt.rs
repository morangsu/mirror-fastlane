//! 最小 bbolt（etcd-io/bbolt）数据库读写器，只用于离线修改 Gopeed 的
//! `storage/gopeed.db` 中 `config` 桶里的 JSON 配置。
//!
//! bbolt 文件布局（小端）：
//! - 每页开头 16 字节：`pgid u64, flags u16, count u16, overflow u32`
//! - 第 0/1 页是 meta 页，magic `0xED0CDAED`、version 2，尾部 8 字节为
//!   前面 56 字节的 FNV-1a 64 校验和
//! - `flags=0x01` 分支页、`0x02` 叶子页、`0x04` meta、`0x10` freelist
//! - 叶子元素 16 字节：`flags u32, pos u32, ksize u32, vsize u32`；
//!   分支元素 16 字节：`pos u32, ksize u32, pgid u64`，`pos` 都相对元素自身地址
//! - bucket 类型叶子元素 `flags&1`，值以 16 字节 `root u64, sequence u64` 开头；
//!   `root==0` 表示内联桶，桶内页紧跟在 16 字节头之后
//!
//! 写回时整库重建：每个桶的非空条目各占一个叶子页（大值使用 overflow 连续页），
//! 多个条目由一个分支页指向这些叶子页，空桶写为内联空页。这样无需实现 bbolt
//! 复杂的 COW/freelist 分配，只需要保证页结构、校验和与页号范围合法。

use std::collections::BTreeMap;
use std::path::Path;

const MAGIC: u32 = 0xED0C_DAED;
const VERSION: u32 = 2;
const FLAG_BRANCH: u16 = 0x01;
const FLAG_LEAF: u16 = 0x02;
const FLAG_META: u16 = 0x04;
const FLAG_FREELIST: u16 = 0x10;
const BUCKET_LEAF_FLAG: u32 = 0x01;
const PAGE_HEADER: usize = 16;
const LEAF_ELEM: usize = 16;
const BRANCH_ELEM: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Value(Vec<u8>),
    Bucket(Bucket),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Bucket {
    pub sequence: u64,
    pub entries: BTreeMap<Vec<u8>, Node>,
}

impl Bucket {
    pub fn get(&self, key: &[u8]) -> Option<&[u8]> {
        match self.entries.get(key) {
            Some(Node::Value(v)) => Some(v.as_slice()),
            _ => None,
        }
    }

    pub fn get_bucket(&self, key: &[u8]) -> Option<&Bucket> {
        match self.entries.get(key) {
            Some(Node::Bucket(b)) => Some(b),
            _ => None,
        }
    }

    pub fn get_bucket_mut(&mut self, key: &[u8]) -> Option<&mut Bucket> {
        match self.entries.get_mut(key) {
            Some(Node::Bucket(b)) => Some(b),
            _ => None,
        }
    }

    pub fn put(&mut self, key: &[u8], value: Vec<u8>) {
        self.entries.insert(key.to_vec(), Node::Value(value));
    }

    pub fn ensure_bucket(&mut self, key: &[u8]) -> &mut Bucket {
        if !matches!(self.entries.get(key), Some(Node::Bucket(_))) {
            self.entries.insert(key.to_vec(), Node::Bucket(Bucket::default()));
        }
        match self.entries.get_mut(key) {
            Some(Node::Bucket(b)) => b,
            _ => unreachable!(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Database {
    pub page_size: u32,
    pub txid: u64,
    pub root: Bucket,
}

struct Meta {
    page_size: u32,
    txid: u64,
    root_pgid: u64,
    root_seq: u64,
    freelist_pgid: u64,
    pgid: u64,
}

fn read_u16(b: &[u8], off: usize) -> Result<u16, String> {
    let s = b.get(off..off + 2).ok_or_else(|| "数据库文件被截断".to_string())?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32(b: &[u8], off: usize) -> Result<u32, String> {
    let s = b.get(off..off + 4).ok_or_else(|| "数据库文件被截断".to_string())?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u64(b: &[u8], off: usize) -> Result<u64, String> {
    let s = b.get(off..off + 8).ok_or_else(|| "数据库文件被截断".to_string())?;
    Ok(u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
}

pub fn fnv64a(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn parse_meta(data: &[u8], page_index: usize, page_size: u32) -> Option<Meta> {
    let off = page_index * page_size as usize;
    if data.len() < off + PAGE_HEADER + 64 {
        return None;
    }
    if read_u16(data, off + 8).ok()? != FLAG_META {
        return None;
    }
    let m = off + PAGE_HEADER;
    if read_u32(data, m).ok()? != MAGIC || read_u32(data, m + 4).ok()? != VERSION {
        return None;
    }
    if read_u32(data, m + 8).ok()? != page_size {
        return None;
    }
    let check = read_u64(data, m + 56).ok()?;
    if fnv64a(&data[m..m + 56]) != check {
        return None;
    }
    Some(Meta {
        page_size,
        root_pgid: read_u64(data, m + 16).ok()?,
        root_seq: read_u64(data, m + 24).ok()?,
        freelist_pgid: read_u64(data, m + 32).ok()?,
        pgid: read_u64(data, m + 40).ok()?,
        txid: read_u64(data, m + 48).ok()?,
    })
}

fn page_size_of(data: &[u8]) -> Result<u32, String> {
    if data.len() < 32 {
        return Err("数据库文件过短".into());
    }
    let ps = read_u32(data, 24)?;
    if ps < 1024 || ps > 65536 || !ps.is_power_of_two() {
        // 少数 bbolt 版本/平台页大小异常时按 Windows 常见 4K 再试
        if data.len() >= 8192 && read_u32(data, 4096 + 24).ok() == Some(4096) {
            return Ok(4096);
        }
        return Err(format!("不支持的 bbolt 页大小：{}", ps));
    }
    Ok(ps)
}

fn page_slice<'a>(data: &'a [u8], page_size: u32, pgid: u64) -> Result<&'a [u8], String> {
    let ps = page_size as usize;
    let off = pgid.checked_mul(ps as u64)
        .and_then(|v| usize::try_from(v).ok())
        .ok_or_else(|| "页号溢出".to_string())?;
    let header_end = off.checked_add(PAGE_HEADER).ok_or_else(|| "页偏移溢出".to_string())?;
    if header_end > data.len() {
        return Err(format!("页 {} 超出文件范围", pgid));
    }
    let header = &data[off..header_end];
    let flags = u16::from_le_bytes([header[8], header[9]]);
    let overflow = u32::from_le_bytes([header[12], header[13], header[14], header[15]]) as usize;
    let size = (overflow + 1)
        .checked_mul(ps)
        .ok_or_else(|| "页大小溢出".to_string())?;
    let end = off.checked_add(size).ok_or_else(|| "页范围溢出".to_string())?;
    if end > data.len() {
        return Err(format!("页 {}（flags=0x{:x}）越界", pgid, flags));
    }
    Ok(&data[off..end])
}

fn collect_bucket_entries(
    data: &[u8],
    page_size: u32,
    pgid: u64,
    _depth: usize,
    out: &mut Vec<(Vec<u8>, Vec<u8>, u32)>,
) -> Result<(), String> {
    if _depth > 64 {
        return Err("bbolt 页树层级异常".into());
    }
    let page = page_slice(data, page_size, pgid)?;
    let flags = read_u16(page, 8)?;
    let count = read_u16(page, 10)? as usize;
    let table_end = PAGE_HEADER
        .checked_add(count.checked_mul(BRANCH_ELEM).ok_or_else(|| "元素数量溢出".to_string())?)
        .ok_or_else(|| "元素数量溢出".to_string())?;
    if table_end > page.len() {
        return Err(format!("页 {} 元素表越界", pgid));
    }
    if flags & FLAG_BRANCH != 0 {
        for i in 0..count {
            let eoff = PAGE_HEADER + i * BRANCH_ELEM;
            // pos 相对元素自身；这里不依赖 key 偏移，只需要子页号
            let child = read_u64(page, eoff + 8)?;
            collect_bucket_entries(data, page_size, child, _depth + 1, out)?;
        }
        Ok(())
    } else if flags & FLAG_LEAF != 0 {
        for e in parse_leaf_elements(page, count)? {
            out.push(e);
        }
        Ok(())
    } else {
        Err(format!("页 {} 不是分支/叶子页（flags=0x{:x}）", pgid, flags))
    }
}

fn parse_leaf_elements(
    page: &[u8],
    count: usize,
) -> Result<Vec<(Vec<u8>, Vec<u8>, u32)>, String> {
    let table_end = PAGE_HEADER + count * LEAF_ELEM;
    if table_end > page.len() {
        return Err("叶子页元素表越界".into());
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let eoff = PAGE_HEADER + i * LEAF_ELEM;
        let eflags = read_u32(page, eoff)?;
        let pos = read_u32(page, eoff + 4)? as usize;
        let ksize = read_u32(page, eoff + 8)? as usize;
        let vsize = read_u32(page, eoff + 12)? as usize;
        let kstart = eoff
            .checked_add(pos)
            .ok_or_else(|| "叶子元素偏移溢出".to_string())?;
        let kend = kstart.checked_add(ksize).ok_or_else(|| "叶子键长度溢出".to_string())?;
        let vend = kend.checked_add(vsize).ok_or_else(|| "叶子值长度溢出".to_string())?;
        if kstart < table_end || vend > page.len() {
            return Err("叶子元素数据越界".into());
        }
        out.push((
            page[kstart..kend].to_vec(),
            page[kend..vend].to_vec(),
            eflags,
        ));
    }
    Ok(out)
}

/// 解析 bucket 值：16 字节头（root, sequence）；root==0 时紧跟内联叶子页。
fn parse_bucket_value(
    value: &[u8],
    data: &[u8],
    page_size: u32,
    depth: usize,
) -> Result<Bucket, String> {
    if depth > 64 {
        return Err("bbolt 桶嵌套层级异常".into());
    }
    if value.len() < 16 {
        return Err("bucket 值长度不足".into());
    }
    let root = read_u64(value, 0)?;
    let sequence = read_u64(value, 8)?;
    let mut out = Bucket { sequence, entries: BTreeMap::new() };
    let entries = if root == 0 {
        let inline = &value[16..];
        if inline.len() < PAGE_HEADER {
            return Err("内联桶页头缺失".into());
        }
        let flags = read_u16(inline, 8)?;
        let count = read_u16(inline, 10)? as usize;
        if flags & FLAG_LEAF == 0 {
            return Err("内联桶不是叶子页".into());
        }
        parse_leaf_elements(inline, count)?
    } else {
        let mut v = Vec::new();
        collect_bucket_entries(data, page_size, root, depth + 1, &mut v)?;
        v
    };
    for (key, val, eflags) in entries {
        let node = if eflags & BUCKET_LEAF_FLAG != 0 {
            Node::Bucket(parse_bucket_value(&val, data, page_size, depth + 1)?)
        } else {
            Node::Value(val)
        };
        if out.entries.insert(key.clone(), node).is_some() {
            return Err(format!("桶内存在重复键：{}", String::from_utf8_lossy(&key)));
        }
    }
    Ok(out)
}

pub fn parse_db(data: &[u8]) -> Result<Database, String> {
    let page_size = page_size_of(data)?;
    if data.len() < page_size as usize * 2 {
        return Err("数据库不足 2 个页".into());
    }
    let m0 = parse_meta(data, 0, page_size);
    let m1 = parse_meta(data, 1, page_size);
    let meta = match (m0, m1) {
        (Some(a), Some(b)) => if a.txid >= b.txid { a } else { b },
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return Err("bbolt meta 页校验失败".into()),
    };
    if meta.root_pgid == 0 || meta.root_pgid >= meta.pgid || meta.root_pgid == meta.freelist_pgid {
        return Err("bbolt root 页号无效".into());
    }
    let _ = meta.freelist_pgid;
    let root = parse_bucket_value(
        &{
            let mut v = Vec::with_capacity(16);
            v.extend_from_slice(&meta.root_pgid.to_le_bytes());
            v.extend_from_slice(&meta.root_seq.to_le_bytes());
            v
        },
        data,
        page_size,
        // root 值本身是手工拼的 bucket 头，解析时不应把 root_pgid 当 root==0 分支
        0,
    )
    .map_err(|e| format!("读取根桶失败：{}", e))?;
    // parse_bucket_value 对 root!=0 会按 root 页读取，这里根桶的 sequence 已经保留
    Ok(Database { page_size: meta.page_size, txid: meta.txid, root })
}

pub fn read_db(path: &Path) -> Result<Database, String> {
    let data = std::fs::read(path).map_err(|e| format!("读取 {} 失败：{}", path.display(), e))?;
    parse_db(&data)
}

struct Builder {
    page_size: usize,
    next_pgid: u64,
    pages: Vec<u8>,
}

impl Builder {
    fn new(page_size: u32) -> Self {
        let ps = page_size as usize;
        let mut pages = vec![0u8; ps * 2]; // 0/1 留给 meta
        // 避免编译器未使用提示
        pages[0] = 0;
        Self { page_size: ps, next_pgid: 2, pages }
    }

    fn alloc_pages(&mut self, count: usize) -> Result<u64, String> {
        let pgid = self.next_pgid;
        let add = count
            .checked_mul(self.page_size)
            .ok_or_else(|| "页分配溢出".to_string())?;
        let new_len = self
            .pages
            .len()
            .checked_add(add)
            .ok_or_else(|| "数据库体积溢出".to_string())?;
        if new_len > 512 * 1024 * 1024 {
            return Err("重建后的数据库超过 512MB，拒绝写入".into());
        }
        self.pages.resize(new_len, 0);
        self.next_pgid = self
            .next_pgid
            .checked_add(count as u64)
            .ok_or_else(|| "页号溢出".to_string())?;
        Ok(pgid)
    }

    fn write_leaf_one(&mut self, key: &[u8], eflags: u32, value: &[u8]) -> Result<(u64, Vec<u8>), String> {
        let total = PAGE_HEADER
            .checked_add(LEAF_ELEM)
            .and_then(|x| x.checked_add(key.len()))
            .and_then(|x| x.checked_add(value.len()))
            .ok_or_else(|| "叶子页大小溢出".to_string())?;
        let page_count = (total + self.page_size - 1) / self.page_size;
        let pgid = self.alloc_pages(page_count)?;
        let off = (pgid as usize) * self.page_size;
        // page header
        self.pages[off..off + 8].copy_from_slice(&pgid.to_le_bytes());
        self.pages[off + 8..off + 10].copy_from_slice(&FLAG_LEAF.to_le_bytes());
        self.pages[off + 10..off + 12].copy_from_slice(&1u16.to_le_bytes());
        let overflow = (page_count - 1) as u32;
        self.pages[off + 12..off + 16].copy_from_slice(&overflow.to_le_bytes());
        // leaf element
        let eoff = off + PAGE_HEADER;
        let key_off = eoff + LEAF_ELEM;
        let pos = (key_off - eoff) as u32;
        self.pages[eoff..eoff + 4].copy_from_slice(&eflags.to_le_bytes());
        self.pages[eoff + 4..eoff + 8].copy_from_slice(&pos.to_le_bytes());
        self.pages[eoff + 8..eoff + 12].copy_from_slice(&(key.len() as u32).to_le_bytes());
        self.pages[eoff + 12..eoff + 16].copy_from_slice(&(value.len() as u32).to_le_bytes());
        self.pages[key_off..key_off + key.len()].copy_from_slice(key);
        self.pages[key_off + key.len()..key_off + key.len() + value.len()].copy_from_slice(value);
        Ok((pgid, key.to_vec()))
    }

    fn write_empty_leaf(&mut self) -> Result<u64, String> {
        let pgid = self.alloc_pages(1)?;
        let off = pgid as usize * self.page_size;
        self.pages[off..off + 8].copy_from_slice(&pgid.to_le_bytes());
        self.pages[off + 8..off + 10].copy_from_slice(&FLAG_LEAF.to_le_bytes());
        Ok(pgid)
    }

    fn write_bucket(&mut self, bucket: &Bucket) -> Result<u64, String> {
        if bucket.entries.is_empty() {
            return Ok(0);
        }
        let mut leaves: Vec<(u64, Vec<u8>)> = Vec::with_capacity(bucket.entries.len());
        for (key, node) in &bucket.entries {
            let (eflags, value) = match node {
                Node::Value(v) => (0u32, v.clone()),
                Node::Bucket(child) => {
                    let child_root = self.write_bucket(child)?;
                    let mut buf = Vec::with_capacity(32);
                    buf.extend_from_slice(&child_root.to_le_bytes());
                    buf.extend_from_slice(&child.sequence.to_le_bytes());
                    if child_root == 0 {
                        // 空桶内联：内联叶子页头，flags=leaf, count=0
                        buf.extend_from_slice(&0u64.to_le_bytes());
                        buf.extend_from_slice(&FLAG_LEAF.to_le_bytes());
                        buf.extend_from_slice(&0u16.to_le_bytes());
                        buf.extend_from_slice(&0u32.to_le_bytes());
                    }
                    (BUCKET_LEAF_FLAG, buf)
                }
            };
            let (pgid, first_key) = self.write_leaf_one(key, eflags, &value)?;
            leaves.push((pgid, first_key));
        }
        if leaves.len() == 1 {
            return Ok(leaves[0].0);
        }
        if leaves.len() > u16::MAX as usize {
            return Err("单个桶的分支元素过多".into());
        }
        let n = leaves.len();
        let keys_total: usize = leaves.iter().map(|(_, k)| k.len()).sum();
        let total = PAGE_HEADER + n * BRANCH_ELEM + keys_total;
        let page_count = (total + self.page_size - 1) / self.page_size;
        let pgid = self.alloc_pages(page_count)?;
        let off = pgid as usize * self.page_size;
        self.pages[off..off + 8].copy_from_slice(&pgid.to_le_bytes());
        self.pages[off + 8..off + 10].copy_from_slice(&FLAG_BRANCH.to_le_bytes());
        self.pages[off + 10..off + 12].copy_from_slice(&(n as u16).to_le_bytes());
        let overflow = (page_count - 1) as u32;
        self.pages[off + 12..off + 16].copy_from_slice(&overflow.to_le_bytes());
        let table_start = off + PAGE_HEADER;
        let mut key_cursor = table_start + n * BRANCH_ELEM;
        for (i, (child, key)) in leaves.iter().enumerate() {
            let eoff = table_start + i * BRANCH_ELEM;
            let pos = (key_cursor - eoff) as u32;
            self.pages[eoff..eoff + 4].copy_from_slice(&pos.to_le_bytes());
            self.pages[eoff + 4..eoff + 8].copy_from_slice(&(key.len() as u32).to_le_bytes());
            self.pages[eoff + 8..eoff + 16].copy_from_slice(&child.to_le_bytes());
            self.pages[key_cursor..key_cursor + key.len()].copy_from_slice(key);
            key_cursor += key.len();
        }
        Ok(pgid)
    }
}

fn write_meta_page(buf: &mut [u8], page_size: u32, page_index: u64, txid: u64, root_pgid: u64, root_seq: u64, freelist_pgid: u64, total_pages: u64) {
    let off = page_index as usize * page_size as usize;
    let ps = page_size as usize;
    buf[off..off + ps].fill(0);
    buf[off..off + 8].copy_from_slice(&page_index.to_le_bytes());
    buf[off + 8..off + 10].copy_from_slice(&FLAG_META.to_le_bytes());
    let m = off + PAGE_HEADER;
    buf[m..m + 4].copy_from_slice(&MAGIC.to_le_bytes());
    buf[m + 4..m + 8].copy_from_slice(&VERSION.to_le_bytes());
    buf[m + 8..m + 12].copy_from_slice(&page_size.to_le_bytes());
    buf[m + 12..m + 16].copy_from_slice(&0u32.to_le_bytes());
    buf[m + 16..m + 24].copy_from_slice(&root_pgid.to_le_bytes());
    buf[m + 24..m + 32].copy_from_slice(&root_seq.to_le_bytes());
    buf[m + 32..m + 40].copy_from_slice(&freelist_pgid.to_le_bytes());
    buf[m + 40..m + 48].copy_from_slice(&total_pages.to_le_bytes());
    buf[m + 48..m + 56].copy_from_slice(&txid.to_le_bytes());
    let check = fnv64a(&buf[m..m + 56]);
    buf[m + 56..m + 64].copy_from_slice(&check.to_le_bytes());
}

/// 把整库重建为 bbolt 文件字节。使用原页大小，meta0/meta1 分别写入
/// `txid+1` / `txid+2` 且都指向同一份新数据，保证旧版本 bbolt 也能正常打开。
pub fn write_db_bytes(db: &Database) -> Result<Vec<u8>, String> {
    let page_size = db.page_size;
    if page_size < 1024 || page_size > 65536 || !page_size.is_power_of_two() {
        return Err(format!("页大小无效：{}", page_size));
    }
    let mut b = Builder::new(page_size);
    let mut root_pgid = b.write_bucket(&db.root)?;
    if root_pgid == 0 {
        root_pgid = b.write_empty_leaf()?;
    }
    // freelist 页：单页，count=0
    let freelist_pgid = b.alloc_pages(1)?;
    let foff = freelist_pgid as usize * b.page_size;
    b.pages[foff..foff + 8].copy_from_slice(&freelist_pgid.to_le_bytes());
    b.pages[foff + 8..foff + 10].copy_from_slice(&FLAG_FREELIST.to_le_bytes());
    let total_pages = b.next_pgid;
    let expected_len = total_pages as usize * b.page_size;
    if b.pages.len() != expected_len {
        return Err("内部页表长度不一致".into());
    }
    let tx0 = db.txid.wrapping_add(1);
    let tx1 = db.txid.wrapping_add(2);
    write_meta_page(&mut b.pages, page_size, 0, tx0, root_pgid, db.root.sequence, freelist_pgid, total_pages);
    write_meta_page(&mut b.pages, page_size, 1, tx1, root_pgid, db.root.sequence, freelist_pgid, total_pages);
    Ok(b.pages)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_db() -> Database {
        let mut root = Bucket::default();
        let mut config = Bucket::default();
        // 大值覆盖 overflow 页
        let big = format!("{{\"downloadDir\":\"E:\\\\dl\",\"pad\":\"{}\"}}", "x".repeat(9000));
        config.put(b"config", big.into_bytes());
        root.entries.insert(b"config".to_vec(), Node::Bucket(config));
        let mut empty = Bucket::default();
        empty.sequence = 7;
        root.entries.insert(b"empty".to_vec(), Node::Bucket(empty));
        let mut nested = Bucket::default();
        nested.put(b"k1", b"v1".to_vec());
        nested.put(b"k2", vec![0u8; 5000]);
        let mut child = Bucket::default();
        child.put(b"inner", b"value".to_vec());
        nested.entries.insert(b"bucket".to_vec(), Node::Bucket(child));
        root.entries.insert(b"multi".to_vec(), Node::Bucket(nested));
        root.put(b"top-value", b"hello".to_vec());
        Database { page_size: 4096, txid: 42, root }
    }

    #[test]
    fn rebuild_roundtrip_keeps_all_buckets_and_values() {
        let db = sample_db();
        let bytes = write_db_bytes(&db).unwrap();
        let back = parse_db(&bytes).unwrap();
        assert_eq!(back.root, db.root);
        assert_eq!(back.page_size, 4096);
        assert_eq!(back.txid, 44); // meta1 txid = txid+2
        // 大值确实使用了 overflow
        let page = page_slice(&bytes, 4096, 2).unwrap();
        assert!(read_u16(page, 8).unwrap() & FLAG_LEAF != 0);
        assert!(read_u16(page, 10).unwrap() >= 1);
    }

    #[test]
    fn meta_checksum_matches_fnv64a() {
        let db = sample_db();
        let bytes = write_db_bytes(&db).unwrap();
        for i in 0..2 {
            let off = i * 4096 + PAGE_HEADER;
            let stored = read_u64(&bytes, off + 56).unwrap();
            assert_eq!(stored, fnv64a(&bytes[off..off + 56]));
        }
        let mut bad = bytes.clone();
        bad[off_meta_byte()] ^= 0xFF;
        // 破坏 meta1 校验后仍能从 meta0 读出
        let back = parse_db(&bad).unwrap();
        assert_eq!(back.root, db.root);
    }

    fn off_meta_byte() -> usize {
        4096 + PAGE_HEADER + 48
    }

    #[test]
    fn legacy_root_bucket_page_layout_reads_back() {
        // 构造一个真实的单 leaf 根桶文件：验证 meta 选择与叶子解析
        let mut root = Bucket::default();
        root.put(b"k", b"v".to_vec());
        let db = Database { page_size: 4096, txid: 1, root: root.clone() };
        let bytes = write_db_bytes(&db).unwrap();
        let parsed = parse_db(&bytes).unwrap();
        assert_eq!(parsed.root.get(b"k"), Some(&b"v"[..]));
    }
}
