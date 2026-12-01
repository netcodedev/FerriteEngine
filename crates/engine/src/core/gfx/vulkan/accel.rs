//! Acceleration structures, for ray queries (`VK_KHR_acceleration_structure`).
//!
//! A bottom level structure is built once from a mesh's buffers, in the
//! upload commands (which run before the frame's draws). A top level one
//! is built in the frame's commands where it is asked: anew, into fresh
//! memory (the last one is retired like any other resource), or, when
//! only its instances' transforms changed, refit in place (after a
//! barrier: the frame before has finished reading it by then).

use ash::vk;
use gpu_allocator::MemoryLocation;

use super::*;

/// An acceleration structure and the memory it lives in.
pub(super) struct Accel {
    pub(super) handle: vk::AccelerationStructureKHR,
    buffer: vk::Buffer,
    allocation: Option<Allocation>,
    size: usize,
    /// Its device address (what a top level instance refers to).
    address: u64,
}

/// Usage of buffers that hold acceleration structures.
const STORAGE_USAGE: vk::BufferUsageFlags = vk::BufferUsageFlags::from_raw(
    vk::BufferUsageFlags::ACCELERATION_STRUCTURE_STORAGE_KHR.as_raw()
        | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS.as_raw(),
);
const SCRATCH_USAGE: vk::BufferUsageFlags = vk::BufferUsageFlags::from_raw(
    vk::BufferUsageFlags::STORAGE_BUFFER.as_raw()
        | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS.as_raw(),
);

/// A static bottom level structure to build with the frame's others
/// (`flush_blas_builds`).
pub(super) struct PendingBlas {
    geometries: Vec<vk::AccelerationStructureGeometryKHR<'static>>,
    ranges: Vec<vk::AccelerationStructureBuildRangeInfoKHR>,
    flags: vk::BuildAccelerationStructureFlagsKHR,
    dst: vk::AccelerationStructureKHR,
    scratch: u64,
}

/// First size of a frame's scratch memory (it doubles when outgrown).
const SCRATCH_ARENA: u64 = 32 << 20;

/// A frame slot's scratch memory for acceleration structure builds.
pub(super) struct ScratchArena {
    buffer: vk::Buffer,
    allocation: Allocation,
    /// Device address of its first usable (aligned) byte.
    address: u64,
    /// Usable bytes from `address`.
    size: u64,
    used: u64,
}

impl ScratchArena {
    /// Free for the frame slot's next commands.
    pub(super) fn reset(&mut self) {
        self.used = 0;
    }
}

impl State {
    pub(super) fn buffer_address(&self, buffer: vk::Buffer) -> u64 {
        unsafe {
            self.gpu
                .device
                .get_buffer_device_address(&vk::BufferDeviceAddressInfo::default().buffer(buffer))
        }
    }

    /// The address of `size` bytes of scratch memory for a build, from
    /// this frame's scratch memory (free again once the frame's commands
    /// ran). One buffer per frame slot, handed out front to back, instead
    /// of a buffer per build: thousands of builds while a city streams in
    /// left as many holes in the allocator, whose search for room grew
    /// with them.
    fn scratch(&mut self, size: u64) -> Option<u64> {
        let align = self.gpu.scratch_alignment.max(1);
        let frame = self.frame;
        if let Some(arena) = self.frames[frame].scratch.as_mut() {
            let offset = arena.used.next_multiple_of(align);
            if offset + size <= arena.size {
                arena.used = offset + size;
                return Some(arena.address + offset);
            }
        }
        // Outgrown: a bigger one (the old one is retired with what this
        // frame recorded using it).
        let old = self.frames[frame].scratch.take();
        let arena_size = old
            .as_ref()
            .map_or(SCRATCH_ARENA, |a| a.size * 2)
            .max((size + align).next_power_of_two());
        if let Some(old) = old {
            self.retire(Retired::Buffer(old.buffer, old.allocation, old.size as usize));
        }
        let (buffer, allocation) =
            self.raw_buffer(arena_size, SCRATCH_USAGE, MemoryLocation::GpuOnly, "acceleration structure scratch")?;
        // Addresses are aligned from the buffer's own (only its start may
        // not be).
        let address = self.buffer_address(buffer).next_multiple_of(align);
        let start = address - self.buffer_address(buffer);
        let usable = arena_size - start;
        self.frames[frame].scratch = Some(ScratchArena { buffer, allocation, address, size: usable, used: size });
        Some(address)
    }

    /// A structure of `ty` big enough for `sizes`, and scratch memory to
    /// build it (retired with this frame).
    fn make_accel(
        &mut self,
        ty: vk::AccelerationStructureTypeKHR,
        sizes: &vk::AccelerationStructureBuildSizesInfoKHR,
    ) -> Option<(Accel, u64)> {
        let accel_fn = self.gpu.accel_fn.clone()?;
        let size = sizes.acceleration_structure_size;
        let (buffer, allocation) = self.raw_buffer(
            size,
            STORAGE_USAGE,
            MemoryLocation::GpuOnly,
            "acceleration structure",
        )?;
        let handle = unsafe {
            accel_fn.create_acceleration_structure(
                &vk::AccelerationStructureCreateInfoKHR::default()
                    .buffer(buffer)
                    .size(size)
                    .ty(ty),
                None,
            )
        };
        let handle = match handle {
            Ok(h) => h,
            Err(e) => {
                self.warn_once(format!("acceleration structure: {e}"));
                self.retire(Retired::Buffer(buffer, allocation, size as usize));
                return None;
            }
        };
        let address = unsafe {
            accel_fn.get_acceleration_structure_device_address(
                &vk::AccelerationStructureDeviceAddressInfoKHR::default()
                    .acceleration_structure(handle),
            )
        };
        let Some(scratch_address) = self.scratch(sizes.build_scratch_size) else {
            unsafe { accel_fn.destroy_acceleration_structure(handle, None) };
            self.retire(Retired::Buffer(buffer, allocation, size as usize));
            return None;
        };
        Some((
            Accel {
                handle,
                buffer,
                allocation: Some(allocation),
                size: size as usize,
                address,
            },
            scratch_address,
        ))
    }

    pub(super) fn create_blas(&mut self, geometries: &[BlasGeometry]) -> RawId {
        self.build_blas(geometries, false, None)
    }

    /// A bottom level structure whose vertices change (written by the GPU
    /// in this frame, a compute program skinning them): built in the
    /// frame's commands where it is asked, and updatable (`update_blas`).
    pub(super) fn create_dynamic_blas(&mut self, geometries: &[BlasGeometry]) -> RawId {
        self.build_blas(geometries, true, None)
    }

    /// Update dynamic structure `id` in place to its geometries' vertices
    /// now (the same geometries it was made from, moved), in the frame's
    /// commands. False if it could not (then make a new one).
    pub(super) fn update_blas(&mut self, id: RawId, geometries: &[BlasGeometry]) -> bool {
        self.accels.contains_key(&id) && self.build_blas(geometries, true, Some(id)) == id
    }

    /// Build a bottom level structure of `geometries`: static ones in the
    /// upload commands, `dynamic` ones (updatable) in the frame's, and with
    /// `update` that one in place.
    fn build_blas(&mut self, geometries: &[BlasGeometry], dynamic: bool, update: Option<RawId>) -> RawId {
        let Some(accel_fn) = self.gpu.accel_fn.clone() else {
            return 0;
        };
        let mut built = Vec::with_capacity(geometries.len());
        let mut ranges = Vec::with_capacity(geometries.len());
        let mut counts = Vec::with_capacity(geometries.len());
        for g in geometries {
            let triangles = g.count / 3;
            if triangles == 0 || g.vertex_count == 0 {
                continue;
            }
            let Some((vertices, _)) = self.use_buffer(g.vertices) else {
                continue;
            };
            let indices = match g.indices {
                Some(id) => match self.use_buffer(id) {
                    Some((b, _)) => Some(b),
                    None => continue,
                },
                None => None,
            };
            let mut data = vk::AccelerationStructureGeometryTrianglesDataKHR::default()
                .vertex_format(vk::Format::R32G32B32_SFLOAT)
                .vertex_data(vk::DeviceOrHostAddressConstKHR {
                    device_address: self.buffer_address(vertices),
                })
                .vertex_stride(g.stride as u64)
                .max_vertex(g.vertex_count - 1);
            data = match indices {
                Some(b) => data.index_type(vk::IndexType::UINT32).index_data(
                    vk::DeviceOrHostAddressConstKHR {
                        device_address: self.buffer_address(b),
                    },
                ),
                None => data.index_type(vk::IndexType::NONE_KHR),
            };
            built.push(
                vk::AccelerationStructureGeometryKHR::default()
                    .geometry_type(vk::GeometryTypeKHR::TRIANGLES)
                    .geometry(vk::AccelerationStructureGeometryDataKHR { triangles: data })
                    .flags(if g.opaque {
                        vk::GeometryFlagsKHR::OPAQUE
                    } else {
                        vk::GeometryFlagsKHR::NO_DUPLICATE_ANY_HIT_INVOCATION
                    }),
            );
            ranges.push(
                vk::AccelerationStructureBuildRangeInfoKHR::default().primitive_count(triangles),
            );
            counts.push(triangles);
        }
        if built.is_empty() {
            return 0;
        }
        let flags = if dynamic {
            vk::BuildAccelerationStructureFlagsKHR::PREFER_FAST_BUILD
                | vk::BuildAccelerationStructureFlagsKHR::ALLOW_UPDATE
        } else {
            vk::BuildAccelerationStructureFlagsKHR::PREFER_FAST_TRACE
        };
        let mut info = vk::AccelerationStructureBuildGeometryInfoKHR::default()
            .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL)
            .flags(flags)
            .mode(vk::BuildAccelerationStructureModeKHR::BUILD)
            .geometries(&built);
        let mut sizes = vk::AccelerationStructureBuildSizesInfoKHR::default();
        unsafe {
            accel_fn.get_acceleration_structure_build_sizes(
                vk::AccelerationStructureBuildTypeKHR::DEVICE,
                &info,
                &counts,
                &mut sizes,
            );
        }
        if let Some(id) = update {
            let Some(handle) = self.accels.get(&id).map(|a| a.handle) else {
                return 0;
            };
            let Some(scratch) = self.scratch(sizes.update_scratch_size) else {
                return 0;
            };
            let info = info
                .mode(vk::BuildAccelerationStructureModeKHR::UPDATE)
                .src_acceleration_structure(handle)
                .dst_acceleration_structure(handle)
                .scratch_data(vk::DeviceOrHostAddressKHR { device_address: scratch });
            self.interrupt_rendering();
            let cmd = self.cmd();
            // After what wrote the vertices, and the frame before traced
            // through it.
            self.global_barrier(cmd);
            unsafe { accel_fn.cmd_build_acceleration_structures(cmd, &[info], &[&ranges]) };
            self.global_barrier(cmd);
            return id;
        }
        let Some((accel, scratch)) =
            self.make_accel(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL, &sizes)
        else {
            return 0;
        };
        info = info.dst_acceleration_structure(accel.handle).scratch_data(
            vk::DeviceOrHostAddressKHR {
                device_address: scratch,
            },
        );
        if dynamic {
            self.interrupt_rendering();
            let cmd = self.cmd();
            // After what wrote the vertices this frame.
            self.global_barrier(cmd);
            unsafe { accel_fn.cmd_build_acceleration_structures(cmd, &[info], &[&ranges]) };
            self.global_barrier(cmd);
            let id = self.id();
            self.accels.insert(id, accel);
        self.buffer_epoch += 1;
            return id;
        }
        // Built with the frame's other new structures in one go, at the
        // end of the upload commands (after the copies that filled the
        // meshes' buffers): a barrier and a build each cost the GPU ~0.2 ms
        // apiece while a city streamed in (see `flush_blas_builds`).
        let geometries: Vec<vk::AccelerationStructureGeometryKHR<'static>> =
            built.into_iter().map(|g| vk::AccelerationStructureGeometryKHR { _marker: std::marker::PhantomData, ..g }).collect();
        self.pending_blas.push(PendingBlas { geometries, ranges, flags, dst: accel.handle, scratch });
        let id = self.id();
        self.accels.insert(id, accel);
        self.buffer_epoch += 1;
        id
    }

    /// Record the static bottom level structures asked for since the last
    /// time, in the upload commands: one barrier after the uploads, then
    /// all builds in one command (their scratch memory does not overlap).
    pub(super) fn flush_blas_builds(&mut self) {
        if self.pending_blas.is_empty() {
            return;
        }
        let Some(accel_fn) = self.gpu.accel_fn.clone() else {
            self.pending_blas.clear();
            return;
        };
        let pending = std::mem::take(&mut self.pending_blas);
        let infos: Vec<vk::AccelerationStructureBuildGeometryInfoKHR> = pending
            .iter()
            .map(|p| {
                vk::AccelerationStructureBuildGeometryInfoKHR::default()
                    .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL)
                    .flags(p.flags)
                    .mode(vk::BuildAccelerationStructureModeKHR::BUILD)
                    .geometries(&p.geometries)
                    .dst_acceleration_structure(p.dst)
                    .scratch_data(vk::DeviceOrHostAddressKHR { device_address: p.scratch })
            })
            .collect();
        let ranges: Vec<&[vk::AccelerationStructureBuildRangeInfoKHR]> = pending.iter().map(|p| p.ranges.as_slice()).collect();
        let upload = self.upload_cmd();
        self.global_barrier(upload);
        unsafe { accel_fn.cmd_build_acceleration_structures(upload, &infos, &ranges) };
        drop(infos);
        drop(ranges);
        // Keep the lists' room for the next frame.
        let mut pending = pending;
        pending.clear();
        self.pending_blas = pending;
    }

    /// Build top level structure `tlas` (0: a new one) from `instances`;
    /// with `refit`, update it in place (the instances are the same ones
    /// as when it was built, moved).
    /// `gpu`: a buffer holding more instances, as records already, and how
    /// many: copied in after `instances`.
    pub(super) fn build_tlas(&mut self, tlas: RawId, instances: &[TlasInstance], gpu: Option<(RawId, u32)>, refit: bool) -> RawId {
        let Some(accel_fn) = self.gpu.accel_fn.clone() else {
            return 0;
        };
        // The instances, in memory the build reads from the host's writes.
        let records: Vec<vk::AccelerationStructureInstanceKHR> = instances
            .iter()
            .filter_map(|i| {
                let blas = self.accels.get(&i.blas)?;
                let m = &i.transform;
                Some(vk::AccelerationStructureInstanceKHR {
                    transform: vk::TransformMatrixKHR {
                        matrix: [
                            m[0][0], m[0][1], m[0][2], m[0][3], m[1][0], m[1][1], m[1][2], m[1][3],
                            m[2][0], m[2][1], m[2][2], m[2][3],
                        ],
                    },
                    instance_custom_index_and_mask: vk::Packed24_8::new(
                        i.custom & 0xFF_FFFF,
                        i.mask,
                    ),
                    instance_shader_binding_table_record_offset_and_flags: vk::Packed24_8::new(
                        0,
                        vk::GeometryInstanceFlagsKHR::TRIANGLE_FACING_CULL_DISABLE.as_raw() as u8,
                    ),
                    acceleration_structure_reference: vk::AccelerationStructureReferenceKHR {
                        device_handle: blas.address,
                    },
                })
            })
            .collect();
        // In host-visible memory of a power of two bytes, so the next frames'
        // instances (their count changes all the time while driving) reuse
        // it from `spare` instead of making ever new sizes.
        let record = std::mem::size_of::<vk::AccelerationStructureInstanceKHR>();
        let gpu = gpu.and_then(|(id, count)| {
            let buf = self.buffers.get(&id)?;
            let count = count.min((buf.size / record) as u32);
            (count > 0).then_some((buf.buffer, count))
        });
        let gpu_count = gpu.map_or(0, |(_, count)| count);
        let bytes = (record * (records.len() + gpu_count as usize).max(1)).next_power_of_two();
        let Some((instance_buffer, instance_allocation, ptr)) = self.storage(BufferMemory::Dynamic, bytes) else {
            return tlas;
        };
        if !ptr.is_null() {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    records.as_ptr() as *const u8,
                    ptr,
                    std::mem::size_of_val(records.as_slice()),
                );
            }
        }
        let instance_address = self.buffer_address(instance_buffer);
        self.retire(Retired::Buffer(instance_buffer, instance_allocation, bytes));

        let geometry = [vk::AccelerationStructureGeometryKHR::default()
            .geometry_type(vk::GeometryTypeKHR::INSTANCES)
            .geometry(vk::AccelerationStructureGeometryDataKHR {
                instances: vk::AccelerationStructureGeometryInstancesDataKHR::default().data(
                    vk::DeviceOrHostAddressConstKHR {
                        device_address: instance_address,
                    },
                ),
            })];
        let count = records.len() as u32 + gpu_count;
        let mut info = vk::AccelerationStructureBuildGeometryInfoKHR::default()
            .ty(vk::AccelerationStructureTypeKHR::TOP_LEVEL)
            .flags(
                vk::BuildAccelerationStructureFlagsKHR::PREFER_FAST_BUILD
                    | vk::BuildAccelerationStructureFlagsKHR::ALLOW_UPDATE,
            )
            .mode(vk::BuildAccelerationStructureModeKHR::BUILD)
            .geometries(&geometry);
        let mut sizes = vk::AccelerationStructureBuildSizesInfoKHR::default();
        unsafe {
            accel_fn.get_acceleration_structure_build_sizes(
                vk::AccelerationStructureBuildTypeKHR::DEVICE,
                &info,
                &[count],
                &mut sizes,
            );
        }
        let range = [vk::AccelerationStructureBuildRangeInfoKHR::default().primitive_count(count)];
        let existing = if refit { self.accels.get(&tlas).map(|a| a.handle) } else { None };
        if let Some(handle) = existing {
            let Some(scratch) = self.scratch(sizes.update_scratch_size) else {
                return tlas;
            };
            let info = info
                .mode(vk::BuildAccelerationStructureModeKHR::UPDATE)
                .src_acceleration_structure(handle)
                .dst_acceleration_structure(handle)
                .scratch_data(vk::DeviceOrHostAddressKHR { device_address: scratch });
            self.interrupt_rendering();
            let cmd = self.cmd();
            self.copy_gpu_records(cmd, gpu, instance_buffer, records.len() * record);
            // After the frame before traced through it.
            self.global_barrier(cmd);
            unsafe { accel_fn.cmd_build_acceleration_structures(cmd, &[info], &[&range]) };
            self.global_barrier(cmd);
            return tlas;
        }
        let Some((accel, scratch)) =
            self.make_accel(vk::AccelerationStructureTypeKHR::TOP_LEVEL, &sizes)
        else {
            return tlas;
        };
        info = info.dst_acceleration_structure(accel.handle).scratch_data(
            vk::DeviceOrHostAddressKHR {
                device_address: scratch,
            },
        );
        // Outside rendering, after what wrote the bottom level structures,
        // before what traces rays through it.
        self.interrupt_rendering();
        let cmd = self.cmd();
        self.copy_gpu_records(cmd, gpu, instance_buffer, records.len() * record);
        self.global_barrier(cmd);
        unsafe { accel_fn.cmd_build_acceleration_structures(cmd, &[info], &[&range]) };
        self.global_barrier(cmd);
        let id = if tlas != 0 && self.accels.contains_key(&tlas) {
            self.destroy_accel(tlas);
            tlas
        } else {
            self.id()
        };
        self.accels.insert(id, accel);
        self.buffer_epoch += 1;
        id
    }

    /// Copy the records the GPU wrote (`gpu`: their buffer and count) into
    /// a top level build's instances at `offset` bytes, after what wrote
    /// them (a compute program: its own barrier comes after it).
    fn copy_gpu_records(&self, cmd: vk::CommandBuffer, gpu: Option<(vk::Buffer, u32)>, instances: vk::Buffer, offset: usize) {
        let Some((source, count)) = gpu else {
            return;
        };
        let size = (count as usize * std::mem::size_of::<vk::AccelerationStructureInstanceKHR>()) as u64;
        let region = [vk::BufferCopy::default().src_offset(0).dst_offset(offset as u64).size(size)];
        self.global_barrier(cmd);
        unsafe { self.gpu.device.cmd_copy_buffer(cmd, source, instances, &region) };
    }

    /// The device address of acceleration structure `id` (0: none such).
    pub(super) fn accel_address(&self, id: RawId) -> u64 {
        self.accels.get(&id).map_or(0, |a| a.address)
    }

    /// Let go of acceleration structure `id` once the GPU is done with it.
    pub(super) fn destroy_accel(&mut self, id: RawId) {
        if let Some(mut accel) = self.accels.remove(&id) {
            self.retire(Retired::Accel(accel.handle));
            if let Some(allocation) = accel.allocation.take() {
                self.retire(Retired::Buffer(accel.buffer, allocation, accel.size));
            }
        }
    }
}
