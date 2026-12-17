//! A call graph of compiled code that comes without IR, such as the
//! standard library's rlibs, read from the relocations of its object
//! files: a function can only call or take the address of a symbol it has
//! a relocation for. Calls through a pointer leave no relocation, so a
//! function's indirect calls are not seen here.

use std::collections::HashMap;
use std::path::Path;

use object::read::archive::ArchiveFile;
use object::{
    BinaryFormat, Object, ObjectSection, ObjectSymbol, RelocationTarget, SectionIndex, SectionKind,
    SymbolKind,
};

#[derive(Debug, Default)]
pub struct ObjectCode {
    pub nodes: Vec<Node>,
}

#[derive(Debug)]
pub struct Node {
    pub name: String,
    /// Visible to other object files; a local node is reachable only
    /// through references in its own object file.
    pub global: bool,
    /// Other global names for the same code, such as `<usize as
    /// Display>::fmt` for `<u64 as Display>::fmt` on a 64-bit target.
    pub aliases: Vec<String>,
    pub refs: Vec<Ref>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ref {
    Node(usize),
    Name(String),
}

impl ObjectCode {
    /// Reads every object file in an rlib or other `ar` archive.
    pub fn add_archive(&mut self, path: &Path) -> Result<(), String> {
        let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let archive = ArchiveFile::parse(&*data).map_err(|e| format!("{}: {e}", path.display()))?;
        for member in archive.members() {
            let member = member.map_err(|e| format!("{}: {e}", path.display()))?;
            let name = String::from_utf8_lossy(member.name());
            if !name.ends_with(".o") {
                continue;
            }
            let bytes = member
                .data(&*data)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            self.add_object(bytes)
                .map_err(|e| format!("{}({name}): {e}", path.display()))?;
        }
        Ok(())
    }

    pub fn add_object(&mut self, bytes: &[u8]) -> Result<(), String> {
        let file = object::File::parse(bytes).map_err(|e| e.to_string())?;
        let macho = file.format() == BinaryFormat::MachO;
        let normalize = |name: &str| -> String {
            match name.strip_prefix('_') {
                Some(n) if macho => n.to_string(),
                _ => name.to_string(),
            }
        };

        // Each section's defined symbols by address. A symbol covers its
        // section up to the next one; Mach-O records no sizes.
        let mut by_section: HashMap<SectionIndex, Vec<(u64, usize)>> = HashMap::new();
        let mut by_symbol: HashMap<object::SymbolIndex, usize> = HashMap::new();
        for sym in file.symbols() {
            let Some(section) = sym.section_index() else {
                continue;
            };
            if !sym.is_definition() && sym.kind() != SymbolKind::Section {
                continue;
            }
            if sym.kind() == SymbolKind::Section {
                continue;
            }
            let Ok(name) = sym.name() else { continue };
            let entries = by_section.entry(section).or_default();
            let offset = sym.address()
                - file
                    .section_by_index(section)
                    .map(|s| s.address())
                    .unwrap_or(0);
            // Symbols at the same place are one node: keep the first, but
            // let a global name replace an assembler-local label.
            if let Some(&(_, id)) = entries.iter().find(|(a, _)| *a == offset) {
                let node = &mut self.nodes[id];
                if sym.is_global() {
                    if node.global {
                        node.aliases.push(normalize(name));
                    } else {
                        node.name = normalize(name);
                        node.global = true;
                    }
                }
                by_symbol.insert(sym.index(), id);
                continue;
            }
            let id = self.nodes.len();
            self.nodes.push(Node {
                name: normalize(name),
                global: sym.is_global(),
                aliases: Vec::new(),
                refs: Vec::new(),
            });
            entries.push((offset, id));
            by_symbol.insert(sym.index(), id);
        }
        for entries in by_section.values_mut() {
            entries.sort();
        }

        let mut section_nodes: HashMap<SectionIndex, usize> = HashMap::new();
        let mut node_at = |nodes: &mut Vec<Node>, section: SectionIndex, offset: u64| -> usize {
            if let Some(entries) = by_section.get(&section) {
                let i = entries.partition_point(|(a, _)| *a <= offset);
                if i > 0 {
                    return entries[i - 1].1;
                }
                if let Some(&(_, id)) = entries.first() {
                    return id;
                }
            }
            *section_nodes.entry(section).or_insert_with(|| {
                nodes.push(Node {
                    name: format!("<section {}>", section.0),
                    global: false,
                    aliases: Vec::new(),
                    refs: Vec::new(),
                });
                nodes.len() - 1
            })
        };

        for section in file.sections() {
            if !scanned(&section) {
                continue;
            }
            let index = section.index();
            for (offset, reloc) in section.relocations() {
                let from = node_at(&mut self.nodes, index, offset);
                let to = match reloc.target() {
                    RelocationTarget::Symbol(si) => {
                        let Ok(sym) = file.symbol_by_index(si) else {
                            continue;
                        };
                        if let Some(&id) = by_symbol.get(&si) {
                            Ref::Node(id)
                        } else if sym.kind() == SymbolKind::Section {
                            let Some(target) = sym.section_index() else {
                                continue;
                            };
                            Ref::Node(node_at(
                                &mut self.nodes,
                                target,
                                reloc.addend().max(0) as u64,
                            ))
                        } else if sym.is_undefined() {
                            match sym.name() {
                                Ok(name) if !name.is_empty() => Ref::Name(normalize(name)),
                                _ => continue,
                            }
                        } else {
                            continue;
                        }
                    }
                    RelocationTarget::Section(target) => Ref::Node(node_at(
                        &mut self.nodes,
                        target,
                        reloc.addend().max(0) as u64,
                    )),
                    _ => continue,
                };
                if to != Ref::Node(from) && !self.nodes[from].refs.contains(&to) {
                    self.nodes[from].refs.push(to);
                }
            }
        }
        Ok(())
    }
}

fn scanned(section: &object::Section) -> bool {
    match section.kind() {
        SectionKind::Text
        | SectionKind::Data
        | SectionKind::ReadOnlyData
        | SectionKind::ReadOnlyDataWithRel
        | SectionKind::ReadOnlyString
        | SectionKind::Tls => {}
        _ => return false,
    }
    let name = section.name().unwrap_or("");
    !(name.contains("eh_frame")
        || name.contains("compact_unwind")
        || name.contains("debug")
        || name.contains("llvmbc"))
}
