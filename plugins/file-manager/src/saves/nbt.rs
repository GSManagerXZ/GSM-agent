use anyhow::{Context, Result, bail, ensure};
use std::io::Read;

pub(super) const MAX: usize = 32 << 20;

pub(super) fn validate(bytes: &[u8], bedrock: bool) -> Result<()> {
    ensure!(bytes.len() <= MAX, "level.dat 超过 32 MiB");
    let mut data = Vec::new();
    let payload = if bedrock {
        ensure!(bytes.len() >= 8, "基岩版 level.dat 缺少版本和长度");
        let version = u32::from_le_bytes(bytes[..4].try_into()?);
        let len = u32::from_le_bytes(bytes[4..8].try_into()?);
        ensure!(
            version > 0 && version <= i32::MAX as u32 && len as usize == bytes.len() - 8,
            "基岩版 level.dat 头部无效"
        );
        &bytes[8..]
    } else {
        let mut gz = flate2::bufread::GzDecoder::new(bytes);
        (&mut gz)
            .take(MAX as u64 + 1)
            .read_to_end(&mut data)
            .context("Java level.dat gzip 解码失败")?;
        ensure!(
            data.len() <= MAX && gz.into_inner().is_empty(),
            "Java level.dat 过大或包含尾随数据"
        );
        &data[..]
    };
    let mut p = Parser {
        rest: payload,
        little: bedrock,
        budget: 2_000_000,
    };
    ensure!(p.byte()? == 10, "NBT 根必须是 Compound");
    p.string()?;
    p.tag(10, 0)?;
    ensure!(p.rest.is_empty(), "NBT 尾随数据");
    Ok(())
}

struct Parser<'a> {
    rest: &'a [u8],
    little: bool,
    budget: usize,
}
impl<'a> Parser<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (v, rest) = self.rest.split_at_checked(n).context("NBT 截断")?;
        self.rest = rest;
        Ok(v)
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn string(&mut self) -> Result<&'a [u8]> {
        let b = self.take(2)?.try_into()?;
        let n = if self.little {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        };
        let v = self.take(n as usize)?;
        if self.little {
            std::str::from_utf8(v)?;
        } else {
            // Java DataInput.readUTF uses modified UTF-8 (including UTF-16 surrogate pairs).
            let mut s = v;
            while !s.is_empty() {
                let n = match s[0] {
                    0..=127 => 1,
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    _ => bail!("NBT UTF 编码无效"),
                };
                ensure!(
                    s.len() >= n && s[1..n].iter().all(|x| x & 0xc0 == 0x80),
                    "NBT UTF 编码截断"
                );
                s = &s[n..];
            }
        }
        Ok(v)
    }
    fn count(&mut self) -> Result<usize> {
        let b = self.take(4)?.try_into()?;
        let n = if self.little {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        };
        ensure!(n <= MAX as u32, "NBT 数组长度超限");
        Ok(n as usize)
    }
    fn tag(&mut self, t: u8, depth: usize) -> Result<()> {
        ensure!(depth <= 64 && self.budget > 0, "NBT 深度或元素数量超限");
        self.budget -= 1;
        match t {
            1..=6 => {
                self.take([0, 1, 2, 4, 8, 4, 8][t as usize])?;
            }
            7 | 11 | 12 => {
                let n = self.count()?;
                self.take(
                    n * match t {
                        7 => 1,
                        11 => 4,
                        _ => 8,
                    },
                )?;
            }
            8 => {
                self.string()?;
            }
            9 => {
                let ty = self.byte()?;
                let n = self.count()?;
                ensure!(
                    ty <= 12 && (ty != 0 || n == 0) && n <= self.budget,
                    "NBT 列表类型或长度无效"
                );
                for _ in 0..n {
                    self.tag(ty, depth + 1)?;
                }
            }
            10 => {
                let mut data = false;
                loop {
                    let ty = self.byte()?;
                    if ty == 0 {
                        break;
                    }
                    let name = self.string()?;
                    if depth == 0 && !self.little && name == b"Data" {
                        ensure!(!data && ty == 10, "Java Data 必须是唯一 Compound");
                        data = true;
                    }
                    self.tag(ty, depth + 1)?;
                }
                ensure!(
                    depth != 0 || self.little || data,
                    "Java level.dat 缺少 Data Compound"
                );
            }
            _ => bail!("未知 NBT 标签 {t}"),
        }
        Ok(())
    }
}
