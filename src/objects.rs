//! A call graph of compiled code that comes without IR, such as the
//! standard library's rlibs, read from the relocations of its object
//! files: a function can only call or take the address of a symbol it has
//! a relocation for. Calls through a pointer leave no relocation, so a
//! function's indirect calls are not seen here.

use std::sync::Arc;

use object::read::archive::ArchiveFile;

use crate::hash::FxHashMap;
use object::{
    Architecture, BinaryFormat, Object, ObjectSection, ObjectSymbol, Relocation, RelocationFlags,
    RelocationKind, RelocationTarget, SectionIndex, SectionKind, SymbolIndex, SymbolKind,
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
        let mut to = Vec::new();
        for section in file.sections().filter(scanned) {
            let index = section.index();
            let data = section.data().map_err(|e| e.to_string())?;
            for (offset, reloc) in section.relocations() {
                let from = places.node_at(&mut self.nodes, index, offset);
                to.clear();
                let at = Reloc {
                    file: &file,
                    data,
                    address: section.address().wrapping_add(offset),
                    offset,
                    reloc: &reloc,
                };
                self.targets(&mut places, &at, macho, &mut to)?;
                for &t in &to {
                    if t != Ref::Node(from) && !self.nodes[from].refs.contains(&t) {
                        self.nodes[from].refs.push(t);
                    }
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

    /// What a relocation points to, if it is code or data, added to `to`.
    /// A symbol that cannot be read is an error: its edge would be lost.
    fn targets(
        &mut self,
        places: &mut Places,
        at: &Reloc,
        macho: bool,
        to: &mut Vec<Ref>,
    ) -> Result<(), String> {
        let file = at.file;
        let si = match at.reloc.target() {
            RelocationTarget::Symbol(si) => si,
            RelocationTarget::Section(target) => {
                self.in_section(places, at, target, None, to);
                return Ok(());
            }
            RelocationTarget::Absolute | _ => return Ok(()),
        };
        if let Some(&id) = places.by_symbol.get(&si) {
            to.push(Ref::Node(id));
            return Ok(());
        }
        let sym = file
            .symbol_by_index(si)
            .map_err(|e| format!("relocation symbol {}: {e}", si.0))?;
        if let Some(section) = sym.section_index() {
            // A section's symbol, such as Mach-O's `ltmp`, or a defined
            // symbol without a node of its own: the code at its place.
            let base = file.section_by_index(section).map_or(0, |s| s.address());
            let offset = sym.address().saturating_sub(base);
            if sym.kind() == SymbolKind::Section {
                self.in_section(places, at, section, Some(offset), to);
            } else {
                to.push(Ref::Node(places.node_at(&mut self.nodes, section, offset)));
            }
            return Ok(());
        }
        let name = sym
            .name()
            .ok()
            .filter(|n| !n.is_empty())
            .ok_or_else(|| format!("relocation symbol {} has no name", si.0))?;
        to.push(Ref::Name(self.name_id(normalize(name, macho))));
        Ok(())
    }

    /// The code a relocation relative to a section points to: the node at
    /// the place the relocation names, or every node in the section when
    /// the place cannot be told. `symbol` is where in the section the
    /// symbol it names starts, for one that names a section's symbol.
    fn in_section(
        &mut self,
        places: &mut Places,
        at: &Reloc,
        target: SectionIndex,
        symbol: Option<u64>,
        to: &mut Vec<Ref>,
    ) {
        let section = at.file.section_by_index(target).ok();
        let (address, size) = section.map_or((0, 0), |s| (s.address(), s.size()));
        match place(at, address, symbol).filter(|&offset| offset < size.max(1)) {
            Some(offset) => to.push(Ref::Node(places.node_at(&mut self.nodes, target, offset))),
            None => match places.by_section.get(&target) {
                Some(entries) => to.extend(entries.iter().map(|&(_, id)| Ref::Node(id))),
                None => to.push(Ref::Node(places.node_at(&mut self.nodes, target, 0))),
            },
        }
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

/// One relocation, with the bytes and address of its section.
struct Reloc<'a, 'data> {
    file: &'a object::File<'data>,
    data: &'a [u8],
    /// The address of the relocated bytes.
    address: u64,
    /// Their offset in the section.
    offset: u64,
    reloc: &'a Relocation,
}

impl Reloc<'_, '_> {
    /// The value stored in the relocated bytes, as wide as the field.
    fn stored(&self) -> Option<u64> {
        let bytes = self.data.get(usize::try_from(self.offset).ok()?..)?;
        match self.reloc.size() {
            32 => read_u32(bytes).map(u64::from),
            64 => read_u64(bytes),
            _ => None,
        }
    }
}

/// Where in its target section, at `section_address`, a relocation
/// relative to the section points. `symbol` is where the section's symbol
/// it names starts, when it names one rather than the section. An
/// explicit addend gives the offset; an implicit one is in the bytes it
/// relocates, as on Mach-O and COFF, and is decoded by format and type.
/// None when that cannot be told.
fn place(at: &Reloc, section_address: u64, symbol: Option<u64>) -> Option<u64> {
    let base = symbol.unwrap_or(0);
    if !at.reloc.has_implicit_addend() {
        return base.checked_add(explicit_offset(at.file, at.reloc));
    }
    match (at.reloc.flags(), at.file.architecture()) {
        (RelocationFlags::Coff { typ }, arch) => base.checked_add(coff_offset(typ, arch, at)?),
        (RelocationFlags::MachO { r_type, .. }, arch) => match symbol {
            // An external relocation, to a section's symbol: the stored
            // value, or for arm64 code the addend object reads, is the
            // distance from it.
            Some(base) => base.checked_add(macho_addend(r_type, arch, at)?),
            // A local relocation: the stored value is an address.
            None => macho_local_address(r_type, arch, at)?.checked_sub(section_address),
        },
        _ => None,
    }
}

/// An explicit addend's offset. On x86 a PC-relative field counts from
/// the end of the field, which the addend folds in.
fn explicit_offset(file: &object::File, reloc: &Relocation) -> u64 {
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

/// For COFF, the stored value is the offset from the symbol. Relocation
/// types mean different things on each machine.
fn coff_offset(typ: object::pe::RelocationType, arch: Architecture, at: &Reloc) -> Option<u64> {
    use object::pe;
    let known = match arch {
        Architecture::X86_64 => matches!(
            typ,
            pe::IMAGE_REL_AMD64_ADDR64
                | pe::IMAGE_REL_AMD64_ADDR32
                | pe::IMAGE_REL_AMD64_ADDR32NB
                | pe::IMAGE_REL_AMD64_REL32
                | pe::IMAGE_REL_AMD64_REL32_1
                | pe::IMAGE_REL_AMD64_REL32_2
                | pe::IMAGE_REL_AMD64_REL32_3
                | pe::IMAGE_REL_AMD64_REL32_4
                | pe::IMAGE_REL_AMD64_REL32_5
        ),
        Architecture::Aarch64 => matches!(
            typ,
            pe::IMAGE_REL_ARM64_ADDR64 | pe::IMAGE_REL_ARM64_ADDR32 | pe::IMAGE_REL_ARM64_ADDR32NB
        ),
        // Other machines' types are not decoded: the place is unknown.
        Architecture::Unknown | Architecture::I386 | Architecture::Arm | _ => false,
    };
    if known { at.stored() } else { None }
}

/// The distance from a Mach-O section's symbol an external relocation
/// points to. A PC-relative x86-64 field also counts the bytes of the
/// instruction after it.
fn macho_addend(
    r_type: object::macho::RelocationType,
    arch: Architecture,
    at: &Reloc,
) -> Option<u64> {
    use object::macho;
    match (arch, r_type) {
        // Type 0 is an absolute pointer on x86-64 and arm64 alike.
        (_, macho::X86_64_RELOC_UNSIGNED) => at.stored(),
        (Architecture::X86_64, macho::X86_64_RELOC_SIGNED | macho::X86_64_RELOC_BRANCH) => {
            signed(at, 0)
        }
        (Architecture::X86_64, macho::X86_64_RELOC_SIGNED_1) => signed(at, 1),
        (Architecture::X86_64, macho::X86_64_RELOC_SIGNED_2) => signed(at, 2),
        (Architecture::X86_64, macho::X86_64_RELOC_SIGNED_4) => signed(at, 4),
        (Architecture::Aarch64, _) => u64::try_from(at.reloc.addend()).ok(),
        _ => None,
    }
}

/// A stored 32-bit displacement, plus the instruction bytes after it.
fn signed(at: &Reloc, after: u64) -> Option<u64> {
    let bytes = at.data.get(usize::try_from(at.offset).ok()?..)?;
    let distance = i64::from(i32::from_le_bytes(bytes.get(..4)?.try_into().ok()?));
    after.checked_add_signed(distance)
}

/// The address a local Mach-O relocation holds: an absolute pointer's
/// value, or for x86-64 the end of the instruction plus its displacement.
fn macho_local_address(
    r_type: object::macho::RelocationType,
    arch: Architecture,
    at: &Reloc,
) -> Option<u64> {
    use object::macho;
    let after_field = match (arch, r_type) {
        (_, macho::X86_64_RELOC_UNSIGNED) => return at.stored(),
        (Architecture::X86_64, macho::X86_64_RELOC_SIGNED | macho::X86_64_RELOC_BRANCH) => 4,
        (Architecture::X86_64, macho::X86_64_RELOC_SIGNED_1) => 5,
        (Architecture::X86_64, macho::X86_64_RELOC_SIGNED_2) => 6,
        (Architecture::X86_64, macho::X86_64_RELOC_SIGNED_4) => 8,
        _ => return None,
    };
    let bytes = at.data.get(usize::try_from(at.offset).ok()?..)?;
    let distance = i64::from(i32::from_le_bytes(bytes.get(..4)?.try_into().ok()?));
    at.address
        .checked_add(after_field)?
        .checked_add_signed(distance)
}

fn read_u32(bytes: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?))
}

fn read_u64(bytes: &[u8]) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(..8)?.try_into().ok()?))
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
    // Unwind tables, debug info, and embedded bitcode point at every
    // function without calling any. Matched whole: an ELF function's own
    // section is named after it, `.text.<symbol>`.
    let name = section.name().unwrap_or("");
    let skipped = matches!(
        name,
        ".eh_frame" | "__eh_frame" | "__compact_unwind" | ".llvmbc" | ".llvmcmd" | "__bitcode"
    ) || [".debug_", "__debug_", ".zdebug_", ".debug$"]
        .iter()
        .any(|p| name.starts_with(p));
    !skipped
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

    /// An object with `f`, and `first` and `second` sharing a section,
    /// where `f` calls `second` through the section and `g`, undefined,
    /// and unwind tables point at `f`.
    fn shared_section(format: BinaryFormat) -> Vec<u8> {
        let mut obj = write::Object::new(format, Architecture::X86_64, Endianness::Little);
        let text_f = obj.add_section(Vec::new(), b".text.f".to_vec(), SectionKind::Text);
        let text_h = obj.add_section(Vec::new(), b".text.h".to_vec(), SectionKind::Text);
        let unwind = obj.add_section(Vec::new(), b".eh_frame".to_vec(), SectionKind::ReadOnlyData);
        obj.append_section_data(text_f, &[0x90; 16], 1);
        obj.append_section_data(text_h, &[0x90; 16], 1);
        obj.append_section_data(unwind, &[0; 8], 1);
        let f = obj.add_symbol(symbol(
            "f",
            SymbolSection::Section(text_f),
            SymbolScope::Linkage,
        ));
        for (name, at) in [("first", 0), ("second", 8)] {
            obj.add_symbol(Symbol {
                value: at,
                ..symbol(
                    name,
                    SymbolSection::Section(text_h),
                    SymbolScope::Compilation,
                )
            });
        }
        let g = obj.add_symbol(symbol("g", SymbolSection::Undefined, SymbolScope::Unknown));
        let h_section = obj.section_symbol(text_h);
        // A PC-relative call counts from the end of its 4-byte field, so
        // `second`, at 8, is the addend 4.
        obj.add_relocation(text_f, relative(1, h_section, 4))
            .unwrap();
        obj.add_relocation(text_f, relative(6, g, -4)).unwrap();
        obj.add_relocation(unwind, relative(0, f, 0)).unwrap();
        obj.write().unwrap()
    }

    #[test]
    fn follows_a_call_to_a_symbol_inside_another_section() {
        for format in [BinaryFormat::Elf, BinaryFormat::Coff] {
            let mut code = ObjectCode::default();
            code.add_object(&shared_section(format)).unwrap();
            assert_eq!(
                refs(&code, "f"),
                vec!["second", "undefined g"],
                "{format:?}"
            );
            let into_f = code
                .nodes
                .iter()
                .filter(|n| {
                    n.refs
                        .iter()
                        .any(|r| matches!(r, Ref::Node(k) if &*code.nodes[*k].name == "f"))
                })
                .count();
            assert_eq!(into_f, 0, "{format:?}: unwind tables are not calls");
        }
    }

    #[test]
    fn follows_local_mach_o_relocations_to_the_symbol_they_point_at() {
        // Assembled by clang from the `.s` file beside it: `f` loads, and
        // `table` holds a 32-bit pointer to, a label 8 bytes into
        // `__const`, which is `second`.
        let bytes = include_bytes!("../tests/fixtures/objects/macho-x86_64-local.o");
        let mut code = ObjectCode::default();
        code.add_object(bytes).unwrap();
        assert_eq!(refs(&code, "f"), vec!["second"]);
        assert_eq!(refs(&code, "table"), vec!["second"]);
        assert_eq!(refs(&code, "second"), vec!["undefined malloc"]);
    }

    #[test]
    fn reads_a_function_section_whose_name_says_debug() {
        let mut obj =
            write::Object::new(BinaryFormat::Elf, Architecture::X86_64, Endianness::Little);
        let text = obj.add_section(
            Vec::new(),
            b".text.escape_debug".to_vec(),
            SectionKind::Text,
        );
        obj.append_section_data(text, &[0x90; 8], 1);
        obj.add_symbol(symbol(
            "escape_debug",
            SymbolSection::Section(text),
            SymbolScope::Linkage,
        ));
        let g = obj.add_symbol(symbol("g", SymbolSection::Undefined, SymbolScope::Unknown));
        obj.add_relocation(text, relative(1, g, -4)).unwrap();
        let mut code = ObjectCode::default();
        code.add_object(&obj.write().unwrap()).unwrap();
        assert_eq!(refs(&code, "escape_debug"), vec!["undefined g"]);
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

    proptest::proptest! {
        #[test]
        fn reading_any_bytes_never_panics(bytes in proptest::collection::vec(proptest::num::u8::ANY, 0..512)) {
            let _object = ObjectCode::default().add_object(&bytes);
            let _archive = ObjectCode::default().add_archive(&bytes);
        }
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
