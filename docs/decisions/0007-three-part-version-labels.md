# 0007 — Use three-part version labels

Status: accepted. Date: 2026-12-03.

Prio writes `0.0.3` for the current document format and `0.0.1` for the
earlier format with the same grammar. The old labels `0.3` and `0.1`
remain accepted aliases. Formatting preserves the original header, and
inspection, manifests, and indexing report the label declared in the file.

The proposed PNBS fixture target is labelled `0.0.2` and is outside the
supported document formats. The proposed grammar and its activation work
follow [decision 0004](0004-native-block-syntax.md).

The host interface is labelled `0.0.2`. The host accepts its original
`0.2` spelling for the same function table and continues to check the wire
protocol and build key. New builds record the three-part interface label.

Compiler package versions, project milestones, and the wire protocol are
versioned independently. Existing release tags identify the commits that
were published.
