//! Pool layout description parsed from the label's `vdev_tree` nvlist.
//! The specs carry what a backend opener needs (paths, guids, geometry);
//! turning them into live [`TopVdev`]s is the embedder's job (files in
//! userspace, block devices in the kmod).

use alloc::string::String;
use alloc::vec::Vec;

use zfs_ondisk::nvlist::NvList;

use crate::{Result, SpaError};

/// One leaf device as described by the config.
#[derive(Debug, Clone)]
pub struct LeafSpec {
    pub guid: u64,
    /// Device path as recorded at creation time (absent for e.g. spares).
    pub path: Option<String>,
}

/// One top-level vdev as described by the config, with its DVA vdev id.
#[derive(Debug, Clone)]
pub struct TopEntry {
    pub id: u64,
    pub spec: TopSpec,
}

#[derive(Debug, Clone)]
pub enum TopSpec {
    Leaf(LeafSpec),
    Mirror { children: Vec<LeafSpec> },
    Raidz { children: Vec<LeafSpec>, nparity: u32, ashift: u32 },
}

fn leaf(nv: &NvList) -> Result<LeafSpec> {
    Ok(LeafSpec {
        guid: nv.get_u64("guid").ok_or(SpaError::Unsupported("leaf without guid"))?,
        path: nv.get_str("path").map(String::from),
    })
}

/// Parse a `vdev_tree` nvlist into top-level vdev specs.
///
/// A *label's* vdev_tree describes only the top-level vdev that device
/// belongs to (the full tree lives in the MOS config object), so this
/// usually returns one entry; a "root"-typed tree yields all its children.
pub fn parse_vdev_tree(tree: &NvList) -> Result<Vec<TopEntry>> {
    let tops: Vec<&NvList> = if tree.get_str("type") == Some("root") {
        tree.get_list_array("children")
            .ok_or(SpaError::Unsupported("root vdev without children"))?
            .iter()
            .collect()
    } else {
        alloc::vec![tree]
    };

    let mut out = Vec::with_capacity(tops.len());
    for top in tops {
        let ty = top.get_str("type").ok_or(SpaError::Unsupported("vdev without type"))?;
        let id = top.get_u64("id").ok_or(SpaError::Unsupported("vdev without id"))?;
        let spec = match ty {
            "file" | "disk" => TopSpec::Leaf(leaf(top)?),
            "mirror" => {
                let children = top
                    .get_list_array("children")
                    .ok_or(SpaError::Unsupported("mirror without children"))?
                    .iter()
                    .map(leaf)
                    .collect::<Result<Vec<_>>>()?;
                TopSpec::Mirror { children }
            }
            "raidz" => {
                let children = top
                    .get_list_array("children")
                    .ok_or(SpaError::Unsupported("raidz without children"))?
                    .iter()
                    .map(leaf)
                    .collect::<Result<Vec<_>>>()?;
                TopSpec::Raidz {
                    children,
                    nparity: top
                        .get_u64("nparity")
                        .ok_or(SpaError::Unsupported("raidz without nparity"))?
                        as u32,
                    ashift: top
                        .get_u64("ashift")
                        .ok_or(SpaError::Unsupported("raidz without ashift"))?
                        as u32,
                }
            }
            _ => return Err(SpaError::Unsupported("vdev type")),
        };
        out.push(TopEntry { id, spec });
    }
    Ok(out)
}
