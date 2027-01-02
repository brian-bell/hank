# Hank

Hank brings issues from multiple Beads repositories into a shared view.

## Language

**Hub**:
The derived Beads workspace that Hank queries for issues from its source repositories.

**Hub Generation**:
The identity Hank uses to tell whether the **Hub** is still in the state a read or refresh relied on.

**Snapshot Cache**:
A saved set of issue rows from the **Hub** that Hank can display while it refreshes.

**Hub Lifecycle**:
The creation, refresh, and disposal of the **Hub**, including when **Snapshot Cache** entries can be published or discarded.
