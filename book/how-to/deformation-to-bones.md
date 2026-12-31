# Bake deformation to bones

A simulation cache can be approximated by ordinary linear blend skinning. Keep
vertex count and order fixed when sampling the source, and retain an undeformed
rest mesh. Supply their object-space positions to
`regia_asset_pipeline::skin_decompose::decompose` with `DecompositionOptions`.
Alembic or another cache reader can provide the same `VertexAnimation` structure;
the solver has no importer or exporter dependency.

Start with a modest bone count, 30 iterations and four influences. Inspect the
returned `stats.normalized_rmse` and `max_error`. The four-bone synthetic test
requires RMSE below 0.001 of the mesh extent; this is an acceptance fixture, not a
quality guarantee for arbitrary simulations. A cloth fold or disconnected
fragment motion can need more bones. All samples must keep vertex count and order; count changes are rejected.

The result uses the existing `regia_animation::Skeleton` and per-frame
`LocalBind` poses. Build animation tracks at your source sample times and assign
the sparse `weights` to matching rest-mesh vertices. The bones are independent
roots; their names are fitting labels. Standard skinning multiplies each root
pose by its inverse bind matrix, then blends transformed positions by the
vertex weights. No existing cooked asset or content format changes.

For tools, call [asset.decompose](../agents/skin-decomposition.md) and poll its
background job. Cancellation stops the fit without publishing partial data.
Nothing is saved automatically, so a tool can compare error and size before
writing existing skeleton, mesh and clip assets through its normal cook path.

The implementation is a pure Rust adaptation of the Dem Bones header core,
using nalgebra in place of Eigen. It supports one subject and rigid bones with
convex sparse weights. Hierarchy inference, topology smoothing, transform/weight
locks and exporter Euler conventions are outside this interface.

## Source license

The port retains the pinned source license verbatim:

# BSD 3-Clause License

Copyright (c) 2025 Electronic Arts Inc. All rights reserved.

Redistribution and use in source and binary forms, with or without modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright notice, this list of conditions and the following disclaimer in the documentation and/or other materials provided with the distribution.

3. Neither the name of Electronic Arts, Inc. ("EA") nor the names of its contributors may be used to endorse or promote products derived from this software without specific prior written permission.

4. EA’s marks or logos, including SEED logos, may not be displayed or shared other than as part of a redistribution of this software, provided they are redistributed without modification. No other rights are provided for the use of these marks and logos.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
