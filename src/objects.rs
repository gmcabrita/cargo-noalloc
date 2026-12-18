//! A call graph of compiled code that comes without IR, such as the
//! standard library's rlibs, read from the relocations of its object
//! files: a function can only call or take the address of a symbol it has
//! a relocation for. Calls through a pointer leave no relocation, so a
//! function's indirect calls are not seen here.

use std::collections::HashMap;
use std::path::Path;

use object::read::archive::ArchiveFile;
use object::{
    BinaryFormat, Object, ObjectSection, ObjectSymbol, Relocation, RelocationTarget, SectionIndex,
    SectionKind, SymbolIndex, SymbolKind,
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
        let mut places = self.add_symbols(&file, macho);
        for section in file.sections().filter(scanned) {
            let index = section.index();
            for (offset, reloc) in section.relocations() {
                let from = places.node_at(&mut self.nodes, index, offset);
                let Some(to) = places.target(&mut self.nodes, &file, &reloc, macho) else {
                    continue;
                };
                if to != Ref::Node(from) && !self.nodes[from].refs.contains(&to) {
                    self.nodes[from].refs.push(to);
                }
            }
        }
        Ok(())
    }

    /// Adds a node for each place in the object file that symbols name.
    fn add_symbols(&mut self, file: &object::File, macho: bool) -> Places {
        let mut places = Places::default();
        for sym in file.symbols() {
            let Some(section) = sym.section_index() else {
                continue;
            };
            if !sym.is_definition() || sym.kind() == SymbolKind::Section {
                continue;
            }
            let Ok(name) = sym.name() else { continue };
            let name = normalize(name, macho);
            let entries = places.by_section.entry(section).or_default();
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
                        node.aliases.push(name);
                    } else {
                        node.name = name;
                        node.global = true;
                    }
                }
                places.by_symbol.insert(sym.index(), id);
                continue;
            }
            let id = self.nodes.len();
            self.nodes.push(Node {
                name,
                global: sym.is_global(),
                aliases: Vec::new(),
                refs: Vec::new(),
            });
            entries.push((offset, id));
            places.by_symbol.insert(sym.index(), id);
        }
        for entries in places.by_section.values_mut() {
            entries.sort_unstable();
        }
        places
    }
}

/// The nodes of one object file, by symbol and by place.
#[derive(Default)]
struct Places {
    /// Each section's defined symbols by offset. A symbol covers its
    /// section up to the next one; Mach-O records no sizes.
    by_section: HashMap<SectionIndex, Vec<(u64, usize)>>,
    by_symbol: HashMap<SymbolIndex, usize>,
    /// Nodes for sections no symbol names.
    unnamed: HashMap<SectionIndex, usize>,
}

impl Places {
    /// The node covering an offset in a section.
    fn node_at(&mut self, nodes: &mut Vec<Node>, section: SectionIndex, offset: u64) -> usize {
        if let Some(entries) = self.by_section.get(&section) {
            let i = entries.partition_point(|(a, _)| *a <= offset);
            if let Some(&(_, id)) = entries.get(i.saturating_sub(1)) {
                return id;
            }
        }
        *self.unnamed.entry(section).or_insert_with(|| {
            nodes.push(Node {
                name: format!("<section {}>", section.0),
                global: false,
                aliases: Vec::new(),
                refs: Vec::new(),
            });
            nodes.len() - 1
        })
    }

    /// What a relocation points to, if it is code or data.
    fn target(
        &mut self,
        nodes: &mut Vec<Node>,
        file: &object::File,
        reloc: &Relocation,
        macho: bool,
    ) -> Option<Ref> {
        // A negative addend points before its section; take its start.
        let offset = u64::try_from(reloc.addend()).unwrap_or(0);
        let si = match reloc.target() {
            RelocationTarget::Symbol(si) => si,
            RelocationTarget::Section(target) => {
                return Some(Ref::Node(self.node_at(nodes, target, offset)));
            }
            RelocationTarget::Absolute | _ => return None,
        };
        if let Some(&id) = self.by_symbol.get(&si) {
            return Some(Ref::Node(id));
        }
        let sym = file.symbol_by_index(si).ok()?;
        if sym.kind() == SymbolKind::Section {
            let target = sym.section_index()?;
            return Some(Ref::Node(self.node_at(nodes, target, offset)));
        }
        if !sym.is_undefined() {
            return None;
        }
        let name = sym.name().ok().filter(|n| !n.is_empty())?;
        Some(Ref::Name(normalize(name, macho)))
    }
}

/// A symbol's name as the IR names it: Mach-O adds a leading `_`.
fn normalize(name: &str, macho: bool) -> String {
    match name.strip_prefix('_') {
        Some(n) if macho => n.to_string(),
        _ => name.to_string(),
    }
}

fn scanned(section: &object::Section) -> bool {
    let code_or_data = matches!(
        section.kind(),
        SectionKind::Text
            | SectionKind::Data
            | SectionKind::ReadOnlyData
            | SectionKind::ReadOnlyDataWithRel
            | SectionKind::ReadOnlyString
            | SectionKind::Tls
    );
    if !code_or_data {
        return false;
    }
    let name = section.name().unwrap_or("");
    !(name.contains("eh_frame")
        || name.contains("compact_unwind")
        || name.contains("debug")
        || name.contains("llvmbc"))
}
