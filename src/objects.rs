//! A call graph of compiled code that comes without IR, such as the
//! standard library's rlibs, read from the relocations of its object
//! files: a function can only call or take the address of a symbol it has
//! a relocation for. Calls through a pointer leave no relocation, so a
//! function's indirect calls are not seen here.

use std::sync::Arc;

use object::read::archive::ArchiveFile;

use crate::hash::FxHashMap;
use object::{
    Architecture, BinaryFormat, Object, ObjectSection, ObjectSymbol, Relocation, RelocationKind,
    RelocationTarget, SectionIndex, SectionKind, SymbolIndex, SymbolKind,
};

#[derive(Default)]
pub struct ObjectCode {
    pub nodes: Vec<Node>,
    /// The symbols object files refer to without defining, once each.
    pub names: Vec<Arc<str>>,
    name_ids: FxHashMap<Arc<str>, usize>,
    /// Scratch space for the object file being read, reused for each.
    places: Places,
}

#[derive(Debug)]
pub struct Node {
    pub name: Arc<str>,
    /// Visible to other object files; a local node is reachable only
    /// through references in its own object file.
    pub global: bool,
    /// Other global names for the same code, such as `<usize as
    /// Display>::fmt` for `<u64 as Display>::fmt` on a 64-bit target.
    pub aliases: Vec<Arc<str>>,
    pub refs: Vec<Ref>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ref {
    Node(usize),
    /// A symbol no object file defines, by its index in
    /// [`ObjectCode::names`].
    Name(usize),
}

impl ObjectCode {
    /// Reads every object file in an rlib or other `ar` archive.
    pub fn add_archive(&mut self, data: &[u8]) -> Result<(), String> {
        let archive = ArchiveFile::parse(data).map_err(|e| e.to_string())?;
        for member in archive.members() {
            let member = member.map_err(|e| e.to_string())?;
            let name = String::from_utf8_lossy(member.name());
            if !name.ends_with(".o") {
                continue;
            }
            let bytes = member.data(data).map_err(|e| format!("{name}: {e}"))?;
            self.add_object(bytes).map_err(|e| format!("{name}: {e}"))?;
        }
        Ok(())
    }

    pub fn add_object(&mut self, bytes: &[u8]) -> Result<(), String> {
        let file = object::File::parse(bytes).map_err(|e| e.to_string())?;
        let macho = file.format() == BinaryFormat::MachO;
        let mut places = std::mem::take(&mut self.places);
        places.clear();
        self.add_symbols(&file, macho, &mut places);
        for section in file.sections().filter(scanned) {
            let index = section.index();
            for (offset, reloc) in section.relocations() {
                let from = places.node_at(&mut self.nodes, index, offset);
                let Some(to) = self.target(&mut places, &file, &reloc, macho) else {
                    continue;
                };
                if to != Ref::Node(from) && !self.nodes[from].refs.contains(&to) {
                    self.nodes[from].refs.push(to);
                }
            }
        }
        self.places = places;
        Ok(())
    }

    /// Adds a node for each place in the object file that symbols name.
    fn add_symbols(&mut self, file: &object::File, macho: bool, places: &mut Places) {
        for sym in file.symbols() {
            let Some(section) = sym.section_index() else {
                continue;
            };
            if !sym.is_definition() || sym.kind() == SymbolKind::Section {
                continue;
            }
            let Ok(name) = sym.name() else { continue };
            let name = normalize(name, macho);
            let section_address = file.section_by_index(section).map_or(0, |s| s.address());
            let offset = sym.address().saturating_sub(section_address);
            // Symbols at the same place are one node: keep the first, but
            // let a global name replace an assembler-local label.
            if let Some(&id) = places.at.get(&(section, offset)) {
                let node = &mut self.nodes[id];
                if sym.is_global() {
                    if node.global {
                        node.aliases.push(Arc::from(name));
                    } else {
                        node.name = Arc::from(name);
                        node.global = true;
                    }
                }
                places.by_symbol.insert(sym.index(), id);
                continue;
            }
            let id = self.nodes.len();
            self.nodes.push(Node {
                name: Arc::from(name),
                global: sym.is_global(),
                aliases: Vec::new(),
                refs: Vec::new(),
            });
            places.at.insert((section, offset), id);
            places
                .by_section
                .entry(section)
                .or_default()
                .push((offset, id));
            places.by_symbol.insert(sym.index(), id);
        }
        for entries in places.by_section.values_mut() {
            entries.sort_unstable();
        }
    }

    /// What a relocation points to, if it is code or data.
    fn target(
        &mut self,
        places: &mut Places,
        file: &object::File,
        reloc: &Relocation,
        macho: bool,
    ) -> Option<Ref> {
        let offset = section_offset(file, reloc);
        let si = match reloc.target() {
            RelocationTarget::Symbol(si) => si,
            RelocationTarget::Section(target) => {
                return Some(Ref::Node(places.node_at(&mut self.nodes, target, offset)));
            }
            RelocationTarget::Absolute | _ => return None,
        };
        if let Some(&id) = places.by_symbol.get(&si) {
            return Some(Ref::Node(id));
        }
        let sym = file.symbol_by_index(si).ok()?;
        if sym.kind() == SymbolKind::Section {
            let target = sym.section_index()?;
            return Some(Ref::Node(places.node_at(&mut self.nodes, target, offset)));
        }
        if !sym.is_undefined() {
            return None;
        }
        let name = sym.name().ok().filter(|n| !n.is_empty())?;
        Some(Ref::Name(self.name_id(normalize(name, macho))))
    }

    fn name_id(&mut self, name: &str) -> usize {
        if let Some(&id) = self.name_ids.get(name) {
            return id;
        }
        let id = self.names.len();
        let name: Arc<str> = Arc::from(name);
        self.names.push(name.clone());
        self.name_ids.insert(name, id);
        id
    }
}

/// The nodes of one object file, by symbol and by place.
#[derive(Default)]
struct Places {
    /// Each section's defined symbols by offset. A symbol covers its
    /// section up to the next one; Mach-O records no sizes.
    by_section: FxHashMap<SectionIndex, Vec<(u64, usize)>>,
    at: FxHashMap<(SectionIndex, u64), usize>,
    by_symbol: FxHashMap<SymbolIndex, usize>,
    /// Nodes for sections no symbol names.
    unnamed: FxHashMap<SectionIndex, usize>,
}

impl Places {
    fn clear(&mut self) {
        self.by_section.clear();
        self.at.clear();
        self.by_symbol.clear();
        self.unnamed.clear();
    }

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
                name: Arc::from(format!("<section {}>", section.0)),
                global: false,
                aliases: Vec::new(),
                refs: Vec::new(),
            });
            nodes.len() - 1
        })
    }
}

/// Where in its target section a relocation points. On x86 a PC-relative
/// field counts from the end of the field, which the addend folds in.
/// Implicit addends, stored in the code as on Mach-O, read as 0: the
/// target's first symbol.
fn section_offset(file: &object::File, reloc: &Relocation) -> u64 {
    let mut addend = reloc.addend();
    let pc_relative = matches!(
        reloc.kind(),
        RelocationKind::Relative | RelocationKind::PltRelative | RelocationKind::GotRelative
    );
    if pc_relative
        && matches!(
            file.architecture(),
            Architecture::X86_64 | Architecture::I386
        )
    {
        addend += i64::from(reloc.size() / 8);
    }
    // A negative offset points before its section; take its start.
    u64::try_from(addend).unwrap_or(0)
}

/// A symbol's name as the IR names it: Mach-O adds a leading `_`.
fn normalize(name: &str, macho: bool) -> &str {
    match name.strip_prefix('_') {
        Some(n) if macho => n,
        _ => name,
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

#[cfg(test)]
mod tests {
    use super::*;
    use object::write::{self, Symbol, SymbolSection};
    use object::{Endianness, RelocationEncoding, RelocationFlags, SymbolFlags, SymbolScope};

    fn symbol(name: &str, section: SymbolSection, scope: SymbolScope) -> Symbol {
        Symbol {
            name: name.as_bytes().to_vec(),
            value: 0,
            size: 0,
            kind: SymbolKind::Text,
            scope,
            weak: false,
            section,
            flags: SymbolFlags::None,
        }
    }

    fn relative(offset: u64, symbol: write::SymbolId, addend: i64) -> write::Relocation {
        write::Relocation {
            offset,
            symbol,
            addend,
            flags: RelocationFlags::Generic {
                kind: RelocationKind::Relative,
                encoding: RelocationEncoding::Generic,
                size: 32,
            },
        }
    }

    fn refs(code: &ObjectCode, name: &str) -> Vec<String> {
        let node = code.nodes.iter().find(|n| &*n.name == name).unwrap();
        node.refs
            .iter()
            .map(|r| match *r {
                Ref::Node(k) => code.nodes[k].name.to_string(),
                Ref::Name(k) => format!("undefined {}", code.names[k]),
            })
            .collect()
    }

    #[test]
    fn follows_calls_to_other_sections_and_undefined_symbols() {
        let mut obj =
            write::Object::new(BinaryFormat::Elf, Architecture::X86_64, Endianness::Little);
        let text_f = obj.add_section(Vec::new(), b".text.f".to_vec(), SectionKind::Text);
        let text_h = obj.add_section(Vec::new(), b".text.h".to_vec(), SectionKind::Text);
        let unwind = obj.add_section(Vec::new(), b".eh_frame".to_vec(), SectionKind::ReadOnlyData);
        obj.append_section_data(text_f, &[0x90; 16], 1);
        obj.append_section_data(text_h, &[0x90; 8], 1);
        obj.append_section_data(unwind, &[0; 8], 1);
        let f = obj.add_symbol(symbol(
            "f",
            SymbolSection::Section(text_f),
            SymbolScope::Linkage,
        ));
        obj.add_symbol(symbol(
            "h",
            SymbolSection::Section(text_h),
            SymbolScope::Compilation,
        ));
        let g = obj.add_symbol(symbol("g", SymbolSection::Undefined, SymbolScope::Unknown));
        let h_section = obj.section_symbol(text_h);
        // A PC-relative call counts from the end of its 4-byte field.
        obj.add_relocation(text_f, relative(1, h_section, -4))
            .unwrap();
        obj.add_relocation(text_f, relative(6, g, -4)).unwrap();
        obj.add_relocation(unwind, relative(0, f, 0)).unwrap();
        let bytes = obj.write().unwrap();

        let mut code = ObjectCode::default();
        code.add_object(&bytes).unwrap();
        assert_eq!(refs(&code, "f"), vec!["h", "undefined g"]);
        assert!(refs(&code, "h").is_empty(), "unwind tables are not calls");
    }

    #[test]
    fn drops_the_underscore_mach_o_adds() {
        let mut obj = write::Object::new(
            BinaryFormat::MachO,
            Architecture::Aarch64,
            Endianness::Little,
        );
        let text = obj.section_id(write::StandardSection::Text);
        obj.append_section_data(text, &[0; 8], 4);
        // The writer adds the `_` that Mach-O symbols carry.
        obj.add_symbol(symbol(
            "f",
            SymbolSection::Section(text),
            SymbolScope::Linkage,
        ));
        let mut code = ObjectCode::default();
        code.add_object(&obj.write().unwrap()).unwrap();
        assert_eq!(&*code.nodes[0].name, "f");
        assert!(code.nodes[0].global);
    }

    #[test]
    fn rejects_what_is_not_an_object_file() {
        assert!(ObjectCode::default().add_object(b"not an object").is_err());
        assert!(
            ObjectCode::default()
                .add_archive(b"not an archive")
                .is_err()
        );
    }
}
