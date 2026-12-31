# Mesh processing tools

Open a mesh in Modeling mode, then open **Mesh tools** in the modeling toolbar.
Choose an operation, adjust its parameters and select **Run mesh tool**. Work runs
in the background. The menu shows completion statistics; the editor's task list
can cancel work. Each completed edit is one undo step. Keep the document unchanged
while the job runs; an intervening edit rejects the result.

- **Uniform remesh** redistributes triangles toward one edge length. Start near the
  mesh's current average edge length. Project to original surface keeps the new
  positions on the input triangle surface.
- **Adaptive remesh** uses shorter edges where curvature is high. Set minimum and
  maximum lengths and the desired chord approximation error.
- **Fair surface** minimizes area, or curvature when the checkbox is on. Open
  boundaries stay fixed; curvature also fixes their neighboring vertices. Use the
  current selection as fixed anchors for a closed surface. The agent can also
  pass an explicit fixed-vertex list.
- **Fill holes** triangulates geometric boundary loops up to the specified size.
  New triangles use the chosen material. UV seams are not holes. Refinement and
  fairing of the patch are on by default and keep the existing surface fixed;
  turn them off for triangulation alone.
- **Curvature** measures mean, Gaussian and principal curvature. Full vertex values
  are available in the agent job result.
- **Geodesic distance** measures distance along the surface from the selected
  source vertex index. Disconnected vertices have no distance. This is a numerical
  approximation, so refine the mesh when accuracy matters.
- **Decimate** reduces triangle count with quadric error. Check whether the target
  was reached; protected boundaries and material interfaces can prevent it.

Remeshing and decimation protect boundaries, UV seams and material interfaces;
locked edges can stay outside the requested length band. Topology tools refuse
extra UV channels and explicit marked seams rather than lose that data. Work on a
copy when preparing a mesh for those tools. The toolkit accepts manifold,
consistently oriented triangle meshes with at most 32768 vertices and rejects
zero-area or duplicate triangles.

[Agent parameters, results and errors](../agents/geometry-processing.md).
