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
            for (offset, reloc) in section.relocations() {
                let from = places.node_at(&mut self.nodes, index, offset);
                to.clear();
                self.targets(&mut places, &file, &section, offset, &reloc, macho, &mut to);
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
    #[expect(
        clippy::too_many_arguments,
        reason = "one relocation's context, used once"
    )]
    fn targets(
        &mut self,
        places: &mut Places,
        file: &object::File,
        source: &object::Section,
        at: u64,
        reloc: &Relocation,
        macho: bool,
        to: &mut Vec<Ref>,
    ) {
        let si = match reloc.target() {
            RelocationTarget::Symbol(si) => si,
            RelocationTarget::Section(target) => {
                return self.in_section(places, file, source, at, reloc, target, to);
            }
            RelocationTarget::Absolute | _ => return,
        };
        if let Some(&id) = places.by_symbol.get(&si) {
            return to.push(Ref::Node(id));
        }
        let Ok(sym) = file.symbol_by_index(si) else {
            return;
        };
        if sym.kind() == SymbolKind::Section {
            if let Some(target) = sym.section_index() {
                self.in_section(places, file, source, at, reloc, target, to);
            }
            return;
        }
        if !sym.is_undefined() {
            // A defined symbol that has no node of its own, such as one
            // whose name cannot be read: take the code at its place.
            if let Some(section) = sym.section_index() {
                let base = file.section_by_index(section).map_or(0, |s| s.address());
                let at = sym.address().saturating_sub(base);
                to.push(Ref::Node(places.node_at(&mut self.nodes, section, at)));
            }
            return;
        }
        if let Some(name) = sym.name().ok().filter(|n| !n.is_empty()) {
            to.push(Ref::Name(self.name_id(normalize(name, macho))));
        }
    }

    /// The code a relocation relative to a section points to: the node at
    /// the place the relocation names, or every node in the section when
    /// the place cannot be told.
    #[expect(
        clippy::too_many_arguments,
        reason = "one relocation's context, used once"
    )]
    fn in_section(
        &mut self,
        places: &mut Places,
        file: &object::File,
        source: &object::Section,
        at: u64,
        reloc: &Relocation,
        target: SectionIndex,
        to: &mut Vec<Ref>,
    ) {
        match section_place(file, source, at, reloc, target) {
            Place::At(offset) => {
                to.push(Ref::Node(places.node_at(&mut self.nodes, target, offset)))
            }
            Place::Paired => {}
            Place::Unknown => match places.by_section.get(&target) {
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

/// Where a relocation relative to a section points in it.
#[derive(Debug, PartialEq, Eq)]
enum Place {
    At(u64),
    /// The first of a pair that the second resolves, as an arm64 `adrp`
    /// is by the `add` or load after it.
    Paired,
    Unknown,
}

/// Where in its target section a relocation points. An explicit addend
/// gives the offset; an implicit one is in the bytes it relocates, as on
/// Mach-O and COFF, and is decoded by format and relocation type.
fn section_place(
    file: &object::File,
    source: &object::Section,
    at: u64,
    reloc: &Relocation,
    target: SectionIndex,
) -> Place {
    if !reloc.has_implicit_addend() {
        return Place::At(explicit_offset(file, reloc));
    }
    let (Ok(data), Ok(target)) = (source.data(), file.section_by_index(target)) else {
        return Place::Unknown;
    };
    let Some(bytes) = usize::try_from(at).ok().and_then(|at| data.get(at..)) else {
        return Place::Unknown;
    };
    // The address of the relocated bytes; for arm64, of the instruction.
    let here = source.address().wrapping_add(at);
    let address = match (reloc.flags(), file.architecture()) {
        (RelocationFlags::Coff { typ }, arch) => return coff_offset(typ, arch, bytes),
        (RelocationFlags::MachO { r_type, .. }, Architecture::X86_64) => {
            macho_x86_64_address(r_type, bytes, here)
        }
        (RelocationFlags::MachO { r_type, .. }, Architecture::Aarch64) => {
            match macho_arm64_address(r_type, data, at, here) {
                Some(Place::At(address)) => Some(address),
                Some(place) => return place,
                None => None,
            }
        }
        _ => None,
    };
    match address.and_then(|a| a.checked_sub(target.address())) {
        Some(offset) => Place::At(offset),
        None => Place::Unknown,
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

/// For COFF, the stored value is the offset from the section's start.
/// Relocation types mean different things on each machine.
fn coff_offset(typ: object::pe::RelocationType, arch: Architecture, bytes: &[u8]) -> Place {
    use object::pe;
    let offset = match arch {
        Architecture::X86_64 => match typ {
            pe::IMAGE_REL_AMD64_ADDR64 => read_u64(bytes),
            pe::IMAGE_REL_AMD64_ADDR32
            | pe::IMAGE_REL_AMD64_ADDR32NB
            | pe::IMAGE_REL_AMD64_REL32
            | pe::IMAGE_REL_AMD64_REL32_1
            | pe::IMAGE_REL_AMD64_REL32_2
            | pe::IMAGE_REL_AMD64_REL32_3
            | pe::IMAGE_REL_AMD64_REL32_4
            | pe::IMAGE_REL_AMD64_REL32_5 => read_u32(bytes).map(u64::from),
            _ => None,
        },
        Architecture::Aarch64 => match typ {
            pe::IMAGE_REL_ARM64_ADDR64 => read_u64(bytes),
            pe::IMAGE_REL_ARM64_ADDR32 | pe::IMAGE_REL_ARM64_ADDR32NB => {
                read_u32(bytes).map(u64::from)
            }
            _ => None,
        },
        // Other machines' types are not decoded: the place is unknown.
        Architecture::Unknown | Architecture::I386 | Architecture::Arm | _ => None,
    };
    offset.map_or(Place::Unknown, Place::At)
}

/// For x86-64 Mach-O, an absolute pointer holds the address; a
/// PC-relative field holds the distance from the end of the instruction,
/// which ends that many bytes after the field.
fn macho_x86_64_address(
    r_type: object::macho::RelocationType,
    bytes: &[u8],
    here: u64,
) -> Option<u64> {
    use object::macho;
    let after_field = match r_type {
        macho::X86_64_RELOC_UNSIGNED => return read_u64(bytes),
        macho::X86_64_RELOC_SIGNED | macho::X86_64_RELOC_BRANCH => 4,
        macho::X86_64_RELOC_SIGNED_1 => 5,
        macho::X86_64_RELOC_SIGNED_2 => 6,
        macho::X86_64_RELOC_SIGNED_4 => 8,
        _ => return None,
    };
    let distance = i64::from(i32::from_le_bytes(bytes.get(..4)?.try_into().ok()?));
    here.checked_add(after_field)?.checked_add_signed(distance)
}

/// For arm64 Mach-O, an absolute pointer holds the address. An address
/// built by `adrp` and an `add` or load is decoded from the two
/// instructions at the second's relocation, so the first's is `Paired`.
fn macho_arm64_address(
    r_type: object::macho::RelocationType,
    data: &[u8],
    at: u64,
    here: u64,
) -> Option<Place> {
    use object::macho;
    let at = usize::try_from(at).ok()?;
    match r_type {
        macho::ARM64_RELOC_UNSIGNED => read_u64(data.get(at..)?).map(Place::At),
        macho::ARM64_RELOC_PAGE21 => Some(Place::Paired),
        macho::ARM64_RELOC_PAGEOFF12 => {
            let insn = read_u32(data.get(at..)?)?;
            let (base, low) = page_offset(insn)?;
            let page = preceding_adrp(data, at, here, base)?;
            Some(Place::At(page + low))
        }
        macho::ARM64_RELOC_BRANCH26 => {
            let insn = read_u32(data.get(at..)?)?;
            let words = i64::from(((insn & 0x03ff_ffff) << 6).cast_signed() >> 6);
            here.checked_add_signed(words * 4).map(Place::At)
        }
        _ => None,
    }
}

/// Instructions to look back for the `adrp` an `add` or load pairs with.
const ADRP_DISTANCE_MAX: usize = 16;

/// The page the `adrp` before `at` loads into register `base`.
fn preceding_adrp(data: &[u8], at: usize, here: u64, base: u32) -> Option<u64> {
    (1..=ADRP_DISTANCE_MAX).find_map(|back| {
        let from = at.checked_sub(back * 4)?;
        let insn = read_u32(data.get(from..)?)?;
        let pc = here.checked_sub(u64::try_from(back * 4).ok()?)?;
        adrp_page(insn, pc)
            .filter(|&(rd, _)| rd == base)
            .map(|(_, page)| page)
    })
}

/// For an `adrp`, its destination register and the page it loads.
fn adrp_page(insn: u32, pc: u64) -> Option<(u32, u64)> {
    if insn & 0x9f00_0000 != 0x9000_0000 {
        return None;
    }
    let pages = ((insn >> 5) & 0x7_ffff) << 2 | ((insn >> 29) & 0x3);
    let pages = i64::from((pages << 11).cast_signed() >> 11);
    let page = (pc & !0xfff).checked_add_signed(pages << 12)?;
    Some((insn & 0x1f, page))
}

/// For an `add` of an immediate, or a load or store at an unsigned
/// offset, its base register and the low bits of the address it forms.
fn page_offset(insn: u32) -> Option<(u32, u64)> {
    let base = (insn >> 5) & 0x1f;
    let imm12 = u64::from((insn >> 10) & 0xfff);
    if insn & 0x7f80_0000 == 0x1100_0000 {
        return Some((base, imm12));
    }
    if insn & 0x3b00_0000 == 0x3900_0000 {
        let size = insn >> 30;
        let vector = insn & 0x0400_0000 != 0;
        let scale = if vector && size == 0 && insn & 0x0080_0000 != 0 {
            4
        } else {
            size
        };
        return Some((base, imm12 << scale));
    }
    None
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
    fn decodes_arm64_addresses() {
        let adrp = |rd: u32, pages: u32| 0x9000_0000 | (pages & 3) << 29 | (pages >> 2) << 5 | rd;
        assert_eq!(adrp_page(adrp(1, 3), 0x1234), Some((1, 0x4000)));
        let add = 0x9100_0000 | 0x123 << 10 | 1 << 5 | 1;
        assert_eq!(page_offset(add), Some((1, 0x123)));
        let load_x0 = 0xf940_0000 | 1 << 10 | 1 << 5;
        assert_eq!(
            page_offset(load_x0),
            Some((1, 8)),
            "a 64-bit load scales by 8"
        );
        assert_eq!(page_offset(0xd503_201f), None, "a nop forms no address");

        // `adrp x1` two instructions before the `add x1, x1, #0x10`.
        let mut code = Vec::new();
        for insn in [
            adrp(1, 1),
            0xd503_201f,
            0x9100_0000 | 0x10 << 10 | 1 << 5 | 1,
        ] {
            code.extend_from_slice(&u32::to_le_bytes(insn));
        }
        let pageoff = object::macho::ARM64_RELOC_PAGEOFF12;
        assert_eq!(
            macho_arm64_address(pageoff, &code, 8, 0x2008),
            Some(Place::At(0x3010))
        );
        let page = object::macho::ARM64_RELOC_PAGE21;
        assert_eq!(
            macho_arm64_address(page, &code, 0, 0x2000),
            Some(Place::Paired)
        );
    }

    #[test]
    fn decodes_x86_64_mach_o_displacements() {
        let signed = object::macho::X86_64_RELOC_SIGNED;
        assert_eq!(
            macho_x86_64_address(signed, &16i32.to_le_bytes(), 0x100),
            Some(0x114)
        );
        let signed_4 = object::macho::X86_64_RELOC_SIGNED_4;
        assert_eq!(
            macho_x86_64_address(signed_4, &(-8i32).to_le_bytes(), 0x100),
            Some(0x100)
        );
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
