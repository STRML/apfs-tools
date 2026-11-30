package apfs

import (
	"bytes"
	"context"
	"fmt"
	"io/fs"
	"maps"
	"slices"
	"time"

	"github.com/deploymenttheory/go-apfs-v3/block"
)

// FrozenEdit is the Phase 0 spike: rewrite filesystem-tree nodes inside
// retained snapshots. Nothing upstream does this.
type FrozenEdit struct {
	XIDs         []XID  // snapshots to edit; empty means every snapshot
	Name         string // unique file name to remove; empty relocates one leaf unchanged
	FutureXID    bool   // negative control: stamp nodes with the live transaction
	NoTombstones bool   // omit deleted markers for fresh OIDs at the next view
}

type FrozenReport struct {
	Edited  []XID
	Nodes   int
	Records int
	Freed   uint64
}

func EditFrozen(ctx context.Context, disk MutableSource, edit FrozenEdit, when time.Time) (FrozenReport, error) {
	var report FrozenReport
	stamp, err := buildTime(when)
	if err != nil {
		return report, err
	}
	m, err := openMutationVolume(ctx, disk, "")
	if err != nil {
		return report, err
	}
	if m.history == nil || m.v.Encrypted {
		return report, fmt.Errorf("plaintext volume with snapshots required: %w", fs.ErrInvalid)
	}
	if err = m.editFrozen(edit, &report); err != nil {
		return report, err
	}
	before := m.space.free
	if err = m.commit(stamp); err != nil {
		return report, err
	}
	report.Freed = m.space.free - before
	return report, nil
}

func (m *mutation) editFrozen(edit FrozenEdit, report *FrozenReport) error {
	state, old := m.ownership, m.history
	metadata, err := m.snapshotTree(uint64(m.v.snapMeta), 16)
	if err != nil {
		return err
	}
	replaced := map[uint64]bool{}
	supers := map[uint64]bool{}
	edited := map[XID][]byte{}
	for i, snap := range state.snapshots {
		if len(edit.XIDs) != 0 && !slices.Contains(edit.XIDs, snap.XID) {
			continue
		}
		view := state.views[i]
		view.fs.newOID = m.nextOID
		super, err := m.readObject(uint64(snap.superblock), 13, 0x40000000)
		if err != nil {
			return err
		}
		super = bytes.Clone(super)
		removed, err := m.editFrozenTree(view.fs, edit.Name, super)
		if err != nil {
			return fmt.Errorf("snapshot %d: %w", snap.XID, err)
		}
		if edit.Name != "" && removed == 0 {
			continue
		}
		next := m.xid
		if i+1 < len(state.snapshots) {
			next = uint64(state.snapshots[i+1].XID)
		}
		n, err := m.writeFrozenTree(view.fs, uint64(snap.XID), next, edit, replaced)
		if err != nil {
			return err
		}
		le.PutUint64(super[136:], view.fs.rootNode.oid)
		address, err := m.allocateMetadata(false)
		if err != nil {
			return err
		}
		sealMutationObject(super, address, le.Uint64(super[16:]), le.Uint32(super[24:]), 0)
		if err = m.write(super, address*4096); err != nil {
			return err
		}
		supers[uint64(snap.superblock)] = true
		edited[snap.XID] = super
		old.metadata[address] = true
		if err = patchSnapshot(metadata, snap.XID, 8, address); err != nil {
			return err
		}
		report.Edited = append(report.Edited, snap.XID)
		report.Nodes += n
		report.Records += removed
	}
	if err = m.rebaseFrozenExtents(metadata, edited); err != nil {
		return err
	}
	if err = m.retireFrozen(replaced, supers); err != nil {
		return err
	}
	if err = m.writeTree(metadata, true); err != nil {
		return err
	}
	le.PutUint64(m.super[152:], metadata.rootNode.address)
	return nil
}

func patchSnapshot(metadata *cowTree, xid XID, offset int, address uint64) error {
	key := buildKey(uint64(xid), 1, 0)
	record, ok := metadata.get(key)
	if !ok {
		return corrupt("snapshot metadata record", 0)
	}
	value := bytes.Clone(record.value)
	le.PutUint64(value[offset:], address)
	return metadata.put(key, value)
}

func (m *mutation) editFrozenTree(t *cowTree, name string, super []byte) (int, error) {
	if name == "" {
		for n := t.rootNode; ; n = n.children[0] {
			t.dirty[n] = true
			if n.level == 0 {
				return 0, nil
			}
		}
	}
	var entry *buildRecord
	for _, r := range t.all() {
		if p := prefix(r.key); p.kind == 10 {
			return 0, fmt.Errorf("directory statistics: %w", fs.ErrInvalid)
		} else if p.kind == 9 && string(bytes.TrimRight(r.key[12:], "\x00")) == name {
			if entry != nil {
				return 0, fmt.Errorf("ambiguous name %q: %w", name, fs.ErrInvalid)
			}
			entry = &r
		}
	}
	if entry == nil {
		return 0, nil
	}
	parent, inode := prefix(entry.key).id, le.Uint64(entry.value)
	records := t.records(inode, 3)
	if len(records) != 1 || le.Uint32(records[0].value[56:]) != 1 || le.Uint16(records[0].value[80:])&0xf000 != 0x8000 {
		return 0, fmt.Errorf("not a single-link regular file: %w", fs.ErrInvalid)
	}
	stream := le.Uint64(records[0].value[8:])
	doomed := [][]byte{entry.key}
	for _, r := range t.all() {
		p := prefix(r.key)
		if p.id != inode && p.id != stream {
			continue
		}
		switch {
		case p.kind == 4 && le.Uint16(r.value)&1 != 0, p.kind == 5, p.kind == 12, p.kind == 7:
			return 0, fmt.Errorf("record kind %d out of spike scope: %w", p.kind, fs.ErrInvalid)
		case p.kind == 6 && le.Uint32(r.value) != 1:
			return 0, fmt.Errorf("shared stream: %w", fs.ErrInvalid)
		}
		doomed = append(doomed, r.key)
	}
	dir := t.records(parent, 3)
	if len(dir) != 1 {
		return 0, corrupt("parent inode", 0)
	}
	value := bytes.Clone(dir[0].value)
	le.PutUint32(value[56:], le.Uint32(value[56:])-1)
	if err := t.put(dir[0].key, value); err != nil {
		return 0, err
	}
	for _, key := range doomed {
		if err := t.put(bytes.Clone(key), nil); err != nil {
			return 0, err
		}
	}
	le.PutUint64(super[184:], le.Uint64(super[184:])-1)
	return len(doomed), nil
}

func (m *mutation) writeFrozenTree(t *cowTree, xid, next uint64, edit FrozenEdit, replaced map[uint64]bool) (int, error) {
	for _, n := range t.removed {
		if n.address != 0 {
			replaced[n.address] = true
		}
	}
	t.nodes = t.reachable()
	count := 0
	for _, n := range t.nodes {
		if !t.dirty[n] {
			continue
		}
		if n.address != 0 {
			replaced[n.address] = true
		}
		oid, err := m.nextOID()
		if err != nil {
			return 0, err
		}
		address, err := m.allocateMetadata(true)
		if err != nil {
			return 0, err
		}
		n.oid, n.address = oid, address
		b := t.nodeBytes(n, n == t.rootNode)
		nodeXID := xid
		if edit.FutureXID {
			nodeXID = m.xid
		}
		sealMutationObject(b, oid, nodeXID, le.Uint32(b[24:]), t.subtype)
		if err = m.write(b, address*4096); err != nil {
			return 0, err
		}
		value := make([]byte, 16)
		le.PutUint32(value[4:], 4096)
		le.PutUint64(value[8:], address)
		if err = m.vmap.put(append(buildUint64(oid), buildUint64(xid)...), value); err != nil {
			return 0, err
		}
		if !edit.NoTombstones {
			dead := make([]byte, 16)
			le.PutUint32(dead, 1)
			le.PutUint32(dead[4:], 4096)
			if err = m.vmap.put(append(buildUint64(oid), buildUint64(next)...), dead); err != nil {
				return 0, err
			}
		}
		m.history.metadata[address] = true
		count++
	}
	return count, nil
}

// Re-derive every snapshot's extentref delta from its edited tree, the way
// DeleteSnapshot rebases survivors.
func (m *mutation) rebaseFrozenExtents(metadata *cowTree, edited map[XID][]byte) error {
	state, old := m.ownership, m.history
	var base, all, historical []storageExtent
	for i, snap := range state.snapshots {
		view := state.views[i]
		super := edited[snap.XID]
		if super == nil {
			var err error
			if super, err = m.readObject(uint64(snap.superblock), 13, 0x40000000); err != nil {
				return err
			}
		}
		streams, err := scanStorageStreams(m.ctx, view.fs.all(), m.c.BlockCount, super, false)
		if err != nil {
			return err
		}
		view.refs, err = countStreamExtents(m.ctx, streams.extents)
		if err != nil {
			return err
		}
		normalized, err := normalizeHistoryExtents(m.ctx, view.refs, old.owners)
		if err != nil {
			return err
		}
		records, err := encodeHistoryExtentRecords(m.ctx, normalized, base)
		if err != nil {
			return err
		}
		if !equalSnapshotExtentRecords(view.extents.all(), records) {
			view.extents.newOID = m.nextOID
			for _, n := range view.extents.nodes {
				delete(old.metadata, n.address)
			}
			if err = replaceHistoryExtentRecords(m.ctx, view.extents, records); err != nil {
				return err
			}
			if err = m.writeTree(view.extents, true); err != nil {
				return err
			}
			if err = patchSnapshot(metadata, snap.XID, 0, view.extents.rootNode.address); err != nil {
				return err
			}
			for _, n := range view.extents.nodes {
				old.metadata[n.address] = true
			}
		}
		changes, err := readExtentChanges(records, m.c.BlockCount)
		if err != nil {
			return err
		}
		if base, err = applyExtentChanges(m.ctx, base, changes); err != nil {
			return err
		}
		historical = append(historical, view.refs...)
		all = append(all, view.refs...)
	}
	for _, r := range state.views[len(state.snapshots)].refs {
		if r.refs != 0 {
			all = append(all, r)
		}
	}
	retained, err := countStreamExtents(m.ctx, all)
	if err != nil {
		return err
	}
	if old.data, err = countStreamExtents(m.ctx, historical); err != nil {
		return err
	}
	old.base = base
	return m.retireSnapshotData(state.data, retained)
}

func (m *mutation) retireFrozen(replaced, supers map[uint64]bool) error {
	for _, view := range m.ownership.views {
		for _, n := range view.fs.reachable() {
			delete(replaced, n.address)
		}
	}
	for _, r := range m.vmap.all() {
		if le.Uint32(r.value)&1 != 0 || !replaced[le.Uint64(r.value[8:])] {
			continue
		}
		older, ok := m.vmap.floor(append(bytes.Clone(r.key[:8]), buildUint64(le.Uint64(r.key[8:])-1)...))
		var value []byte
		if ok && bytes.Equal(older.key[:8], r.key[:8]) && le.Uint32(older.value)&1 == 0 {
			value = make([]byte, 16)
			le.PutUint32(value, 1)
			le.PutUint32(value[4:], 4096)
		}
		if err := m.vmap.put(r.key, value); err != nil {
			return err
		}
	}
	for _, address := range slices.Sorted(maps.Keys(replaced)) {
		delete(m.history.metadata, address)
		if err := m.retireMetadata(address, true); err != nil {
			return err
		}
	}
	for _, address := range slices.Sorted(maps.Keys(supers)) {
		delete(m.history.metadata, address)
		if err := m.retireMetadata(address, false); err != nil {
			return err
		}
	}
	return nil
}

// ViewRecords returns every filesystem record of every view, for comparisons.
func ViewRecords(ctx context.Context, source block.Source) (map[XID]map[string]string, error) {
	c, err := Open(source)
	if err != nil {
		return nil, err
	}
	s, err := newStorageChecker(ctx, c)
	if err != nil {
		return nil, err
	}
	if err = s.check(); err != nil {
		return nil, err
	}
	out := map[XID]map[string]string{}
	for _, volume := range s.volumes {
		for i, view := range volume.views {
			xid := XID(0)
			if i < len(volume.snapshots) {
				xid = volume.snapshots[i].XID
			}
			out[xid] = map[string]string{}
			for _, r := range view.fs.all() {
				out[xid][string(r.key)] = string(r.value)
			}
		}
	}
	return out, nil
}
