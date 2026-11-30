package apfs

import (
	"context"
	"fmt"

	"github.com/deploymenttheory/go-apfs-v3/block"
)

// DumpEvidence prints facts about an Apple-written image for docs/design.md.
func DumpEvidence(ctx context.Context, source block.Source) error {
	c, err := Open(source)
	if err != nil {
		return err
	}
	s, err := newStorageChecker(ctx, c)
	if err != nil {
		return err
	}
	if err = s.check(); err != nil {
		return err
	}
	fmt.Printf("container xid %d blocks %d reaper_oid %d\n", c.XID, c.BlockCount, le.Uint64(s.nx[168:]))
	for _, v := range s.volumes {
		deleted, sizes, equal, less := 0, map[uint32]int{}, 0, 0
		versions := map[uint64]int{}
		for _, r := range v.omap.all() {
			versions[le.Uint64(r.key)]++
			if le.Uint32(r.value)&1 != 0 {
				deleted++
				sizes[le.Uint32(r.value[4:])]++
				prev, ok := v.omap.floor(append(buildUint64(le.Uint64(r.key)), buildUint64(le.Uint64(r.key[8:])-1)...))
				if ok && le.Uint64(prev.key) == le.Uint64(r.key) {
					fmt.Printf("deleted marker oid %d xid %d paddr %#x; previous version xid %d paddr %#x same=%t\n", le.Uint64(r.key), le.Uint64(r.key[8:]), le.Uint64(r.value[8:]), le.Uint64(prev.key[8:]), le.Uint64(prev.value[8:]), le.Uint64(prev.value[8:]) == le.Uint64(r.value[8:]))
				} else {
					fmt.Printf("deleted marker oid %d xid %d paddr %#x; no earlier version\n", le.Uint64(r.key), le.Uint64(r.key[8:]), le.Uint64(r.value[8:]))
				}
				continue
			}
			b, err := s.c.object(PhysicalAddress(le.Uint64(r.value[8:])), 0)
			if err != nil {
				return err
			}
			if le.Uint64(b[16:]) == le.Uint64(r.key[8:]) {
				equal++
			} else {
				less++
			}
		}
		multi := 0
		for _, n := range versions {
			if n > 1 {
				multi++
			}
		}
		fmt.Printf("role %#x omap: deleted %d by ov_size %v; o_xid==ok_xid %d, o_xid<ok_xid %d; oids %d, multi-version %d\n", v.v.Role, deleted, sizes, equal, less, len(versions), multi)
		owners := map[uint64]int{}
		for _, view := range v.views {
			for _, n := range view.fs.reachable() {
				owners[n.address]++
			}
		}
		for i, view := range v.views {
			kinds := map[uint8]int{}
			stats := 0
			for _, r := range view.fs.all() {
				p := prefix(r.key)
				kinds[p.kind]++
				if p.kind == 9 && len(r.key) > 12 && string(r.key[12:len(r.key)-1]) == "vm.hds" {
					for _, in := range view.fs.records(le.Uint64(r.value), 3) {
						fmt.Printf("  vm.hds inode %d internal_flags %#x\n", le.Uint64(r.value), le.Uint64(in.value[48:]))
					}
				}
				if p.kind == 3 && le.Uint64(r.value[48:])&2 != 0 {
					stats++
				}
			}
			shared := 0
			nodes := view.fs.reachable()
			for _, n := range nodes {
				if owners[n.address] > 1 {
					shared++
				}
			}
			super, label := v.super, "live"
			if i < len(v.snapshots) {
				super, err = s.reader.readObject(uint64(v.snapshots[i].superblock), 13, 0x40000000)
				if err != nil {
					return err
				}
				label = fmt.Sprint(v.snapshots[i].XID)
			}
			fmt.Printf("view %s: nodes %d shared %d levels %d kinds %v dirstat-inodes %d extref records %d alloc_count %d files %d dirs %d alloced %d freed %d o_xid %d root %#x extref144 %#x snapmeta152 %#x\n",
				label, len(nodes), shared, view.fs.rootNode.level+1, kinds, stats, len(view.extents.all()), le.Uint64(super[88:]), le.Uint64(super[184:]), le.Uint64(super[192:]), le.Uint64(super[224:]), le.Uint64(super[232:]), le.Uint64(super[16:]), le.Uint64(super[136:]), le.Uint64(super[144:]), le.Uint64(super[152:]))
		}
	}
	return nil
}
