// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! PCIe endpoint for testing a guest hypervisor's MMIO and DMA mappings.
//!
//! BAR0 holds the control registers in [`regs`]. BAR2 is the payload BAR. It
//! is either intercepted, so the device counts every access that reaches it, or
//! backed by memory that is mapped directly into the guest. A test compares
//! what software expected to happen with what the device observed.
//!
//! The device also has a one-qword DMA engine for checking IOMMU mappings.

#![forbid(unsafe_code)]

use chipset_device::ChipsetDevice;
use chipset_device::io::IoError;
use chipset_device::io::IoResult;
use chipset_device::mmio::MmioIntercept;
use chipset_device::mmio::RegisterMmioIntercept;
use chipset_device::pci::ByteEnabledDwordRead;
use chipset_device::pci::ByteEnabledDwordWrite;
use chipset_device::pci::PciConfigSpace;
use guestmem::GuestMemory;
use guestmem::MemoryMapper;
use inspect::InspectMut;
use mesh::MeshPayload;
use pci_core::capabilities::pci_express::PciExpressCapability;
use pci_core::cfg_space_emu::BarMemoryKind;
use pci_core::cfg_space_emu::ConfigSpaceType0Emulator;
use pci_core::cfg_space_emu::DeviceBars;
use pci_core::spec::caps::pci_express::DevicePortType;
use pci_core::spec::hwid::ClassCode;
use pci_core::spec::hwid::HardwareIds;
use pci_core::spec::hwid::ProgrammingInterface;
use pci_core::spec::hwid::Subclass;
use thiserror::Error;
use vm_resource::ResourceId;
use vm_resource::kind::PciDeviceHandleKind;
use vmcore::device_state::ChangeDeviceState;
use vmcore::save_restore::RestoreError;
use vmcore::save_restore::SaveError;
use vmcore::save_restore::SaveRestore;
use vmcore::save_restore::SavedStateNotSupported;

/// PCI vendor ID (Microsoft).
pub const VENDOR_ID: u16 = 0x1414;
/// PCI device ID.
pub const DEVICE_ID: u16 = 0xc0f0;

/// BAR0 register offsets. All registers are 64 bits wide.
pub mod regs {
    /// Read-only magic value, [`MAGIC_VALUE`].
    pub const MAGIC: u64 = 0x00;
    /// Payload BAR length in bytes.
    pub const PAYLOAD_LEN: u64 = 0x08;
    /// Payload reads the device has observed. Always zero for a mapped payload.
    pub const READS: u64 = 0x10;
    /// Payload writes the device has observed. Always zero for a mapped payload.
    pub const WRITES: u64 = 0x18;
    /// Payload offset of the most recent observed access.
    pub const LAST_OFFSET: u64 = 0x20;
    /// Write any value to zero the counters.
    pub const RESET_COUNTERS: u64 = 0x28;
    /// How the payload is backed: [`BACKING_INTERCEPTED`] or [`BACKING_MAPPED`].
    pub const BACKING: u64 = 0x30;
    /// DMA address.
    pub const DMA_ADDRESS: u64 = 0x40;
    /// DMA data, a source or destination depending on the command.
    pub const DMA_DATA: u64 = 0x48;
    /// Write a DMA command: [`DMA_READ`] or [`DMA_WRITE`].
    pub const DMA_COMMAND: u64 = 0x50;
    /// Result of the last DMA: [`DMA_IDLE`], [`DMA_OK`], or [`DMA_FAULT`].
    pub const DMA_STATUS: u64 = 0x58;

    /// Value of [`MAGIC`].
    pub const MAGIC_VALUE: u64 = u64::from_le_bytes(*b"PCIeTEST");
    /// Payload accesses exit to the device.
    pub const BACKING_INTERCEPTED: u64 = 1;
    /// Payload memory is mapped into the guest.
    pub const BACKING_MAPPED: u64 = 2;
    /// Read a qword from memory into [`DMA_DATA`].
    pub const DMA_READ: u64 = 1;
    /// Write [`DMA_DATA`] to memory.
    pub const DMA_WRITE: u64 = 2;
    /// No DMA has run.
    pub const DMA_IDLE: u64 = 0;
    /// The DMA completed.
    pub const DMA_OK: u64 = 1;
    /// The DMA was blocked or its target doesn't exist.
    pub const DMA_FAULT: u64 = 2;
}

const CONTROL_LEN: u64 = 0x1000;
const MAX_PAYLOAD_LEN: u64 = 4 << 30;

/// How the payload BAR is backed.
#[derive(Debug, Copy, Clone, PartialEq, Eq, MeshPayload)]
pub enum PayloadBacking {
    /// Accesses exit to the device, which counts them.
    Intercepted,
    /// Memory is mapped directly into the guest.
    Mapped,
}

/// Resource handle for the test endpoint.
#[derive(Debug, MeshPayload)]
pub struct PcieTestDeviceHandle {
    /// Payload BAR length. Must be a power of two of at least 4 KiB.
    pub payload_len: u64,
    /// Payload BAR backing.
    pub backing: PayloadBacking,
}

impl ResourceId<PciDeviceHandleKind> for PcieTestDeviceHandle {
    const ID: &'static str = "pcie_test";
}

/// Errors when creating the device.
#[derive(Debug, Error)]
pub enum CreateError {
    /// The payload length is invalid.
    #[error("payload length {0:#x} must be a power of two from 4 KiB to 4 GiB")]
    InvalidPayloadLen(u64),
    /// Payload memory could not be allocated.
    #[error("failed to allocate {0:#x} bytes of payload memory")]
    Allocate(u64),
    /// A mapped payload needs a memory mapper.
    #[error("this VM does not support mapped device memory")]
    NoMemoryMapper,
    /// Creating the mapped region failed.
    #[error("failed to create the mapped payload region")]
    CreateRegion(#[source] std::io::Error),
}

#[derive(InspectMut, Default)]
struct Observed {
    #[inspect(hex)]
    reads: u64,
    #[inspect(hex)]
    writes: u64,
    #[inspect(hex)]
    last_offset: u64,
}

#[derive(InspectMut, Default)]
struct Dma {
    #[inspect(hex)]
    address: u64,
    #[inspect(hex)]
    data: u64,
    status: u64,
}

/// The test endpoint.
#[derive(InspectMut)]
pub struct PcieTestDevice {
    cfg_space: ConfigSpaceType0Emulator,
    #[inspect(hex)]
    payload_len: u64,
    #[inspect(debug)]
    backing: PayloadBacking,
    /// Contents of an intercepted payload. Empty for a mapped payload.
    #[inspect(skip)]
    payload: Vec<u8>,
    #[inspect(mut)]
    observed: Observed,
    #[inspect(mut)]
    dma: Dma,
    #[inspect(skip)]
    guest_memory: GuestMemory,
}

impl PcieTestDevice {
    /// Creates the device.
    pub fn new(
        register_mmio: &mut dyn RegisterMmioIntercept,
        shared_mem_mapper: Option<&dyn MemoryMapper>,
        guest_memory: GuestMemory,
        handle: &PcieTestDeviceHandle,
    ) -> Result<Self, CreateError> {
        let payload_len = handle.payload_len;
        if !payload_len.is_power_of_two() || !(0x1000..=MAX_PAYLOAD_LEN).contains(&payload_len) {
            return Err(CreateError::InvalidPayloadLen(payload_len));
        }

        let mut payload = Vec::new();
        let payload_memory = match handle.backing {
            PayloadBacking::Intercepted => {
                let len =
                    usize::try_from(payload_len).map_err(|_| CreateError::Allocate(payload_len))?;
                payload
                    .try_reserve_exact(len)
                    .map_err(|_| CreateError::Allocate(payload_len))?;
                payload.resize(len, 0);
                BarMemoryKind::Intercept(
                    register_mmio.new_io_region("pcie-test-payload", payload_len),
                )
            }
            PayloadBacking::Mapped => {
                let len = payload_len as usize;
                let (memory, region) = shared_mem_mapper
                    .ok_or(CreateError::NoMemoryMapper)?
                    .new_region(len, "pcie-test-payload".into())
                    .map_err(CreateError::CreateRegion)?;
                sparse_mmap::alloc_shared_memory(len, "pcie-test-payload")
                    .and_then(|backing| region.map(0, &backing, 0, len, true))
                    .map_err(CreateError::CreateRegion)?;
                BarMemoryKind::SharedMem(memory)
            }
        };

        let bars = DeviceBars::new()
            .bar0(
                CONTROL_LEN,
                BarMemoryKind::Intercept(
                    register_mmio.new_io_region("pcie-test-control", CONTROL_LEN),
                ),
            )
            .bar2(payload_len, payload_memory);

        let cfg_space = ConfigSpaceType0Emulator::new(
            HardwareIds {
                vendor_id: VENDOR_ID,
                device_id: DEVICE_ID,
                revision_id: 0,
                prog_if: ProgrammingInterface::NONE,
                sub_class: Subclass::NONE,
                base_class: ClassCode::UNCLASSIFIED,
                type0_sub_vendor_id: 0,
                type0_sub_system_id: 0,
            },
            vec![Box::new(PciExpressCapability::new(
                DevicePortType::Endpoint,
                None,
            ))],
            Vec::new(),
            bars,
        );

        Ok(Self {
            cfg_space,
            payload_len,
            backing: handle.backing,
            payload,
            observed: Observed::default(),
            dma: Dma::default(),
            guest_memory,
        })
    }

    fn read_control(&self, offset: u64) -> u64 {
        match offset {
            regs::MAGIC => regs::MAGIC_VALUE,
            regs::PAYLOAD_LEN => self.payload_len,
            regs::READS => self.observed.reads,
            regs::WRITES => self.observed.writes,
            regs::LAST_OFFSET => self.observed.last_offset,
            regs::BACKING => match self.backing {
                PayloadBacking::Intercepted => regs::BACKING_INTERCEPTED,
                PayloadBacking::Mapped => regs::BACKING_MAPPED,
            },
            regs::DMA_ADDRESS => self.dma.address,
            regs::DMA_DATA => self.dma.data,
            regs::DMA_STATUS => self.dma.status,
            _ => 0,
        }
    }

    fn write_control(&mut self, offset: u64, value: u64) {
        match offset {
            regs::RESET_COUNTERS => self.observed = Observed::default(),
            regs::DMA_ADDRESS => self.dma.address = value,
            regs::DMA_DATA => self.dma.data = value,
            regs::DMA_COMMAND => self.run_dma(value),
            _ => {}
        }
    }

    fn run_dma(&mut self, command: u64) {
        let result = match command {
            regs::DMA_READ => self
                .guest_memory
                .read_plain::<u64>(self.dma.address)
                .map(|data| self.dma.data = data),
            regs::DMA_WRITE => self
                .guest_memory
                .write_plain(self.dma.address, &self.dma.data),
            _ => return,
        };
        self.dma.status = if result.is_ok() {
            regs::DMA_OK
        } else {
            regs::DMA_FAULT
        };
    }

    fn payload_range(&self, offset: u64, len: usize) -> Option<std::ops::Range<usize>> {
        let start = usize::try_from(offset).ok()?;
        let end = start.checked_add(len)?;
        (end <= self.payload.len()).then_some(start..end)
    }
}

impl ChangeDeviceState for PcieTestDevice {
    fn start(&mut self) {}

    async fn stop(&mut self) {}

    async fn reset(&mut self) {
        self.cfg_space.reset();
        self.payload.fill(0);
        self.observed = Observed::default();
        self.dma = Dma::default();
    }
}

impl ChipsetDevice for PcieTestDevice {
    fn supports_mmio(&mut self) -> Option<&mut dyn MmioIntercept> {
        Some(self)
    }

    fn supports_pci(&mut self) -> Option<&mut dyn PciConfigSpace> {
        Some(self)
    }
}

impl MmioIntercept for PcieTestDevice {
    fn mmio_read(&mut self, addr: u64, data: &mut [u8]) -> IoResult {
        match self.cfg_space.find_bar(addr) {
            Some((0, offset)) => {
                let shift = (offset & 7) as usize;
                let value = self.read_control(offset & !7).to_le_bytes();
                let Some(source) = value.get(shift..shift + data.len()) else {
                    return IoResult::Err(IoError::InvalidAccessSize);
                };
                data.copy_from_slice(source);
                IoResult::Ok
            }
            Some((2, offset)) => {
                let Some(range) = self.payload_range(offset, data.len()) else {
                    return IoResult::Err(IoError::InvalidRegister);
                };
                self.observed.reads += 1;
                self.observed.last_offset = offset;
                data.copy_from_slice(&self.payload[range]);
                IoResult::Ok
            }
            _ => IoResult::Err(IoError::InvalidRegister),
        }
    }

    fn mmio_write(&mut self, addr: u64, data: &[u8]) -> IoResult {
        match self.cfg_space.find_bar(addr) {
            Some((0, offset)) => {
                let Ok(value) = data.try_into().map(u64::from_le_bytes) else {
                    return IoResult::Err(IoError::InvalidAccessSize);
                };
                if offset & 7 != 0 {
                    return IoResult::Err(IoError::UnalignedAccess);
                }
                self.write_control(offset, value);
                IoResult::Ok
            }
            Some((2, offset)) => {
                let Some(range) = self.payload_range(offset, data.len()) else {
                    return IoResult::Err(IoError::InvalidRegister);
                };
                self.observed.writes += 1;
                self.observed.last_offset = offset;
                self.payload[range].copy_from_slice(data);
                IoResult::Ok
            }
            _ => IoResult::Err(IoError::InvalidRegister),
        }
    }
}

impl PciConfigSpace for PcieTestDevice {
    fn pci_cfg_read(&mut self, offset: u16, value: ByteEnabledDwordRead<'_>) -> IoResult {
        self.cfg_space.read_byte_enabled(offset, value)
    }

    fn pci_cfg_write(&mut self, offset: u16, value: ByteEnabledDwordWrite) -> IoResult {
        self.cfg_space.write_byte_enabled(offset, value)
    }
}

impl SaveRestore for PcieTestDevice {
    type SavedState = SavedStateNotSupported;

    fn save(&mut self) -> Result<Self::SavedState, SaveError> {
        Err(SaveError::NotSupported)
    }

    fn restore(&mut self, state: Self::SavedState) -> Result<(), RestoreError> {
        match state {}
    }
}

/// Resource resolver for [`PcieTestDeviceHandle`].
pub mod resolver {
    use super::CreateError;
    use super::PcieTestDevice;
    use super::PcieTestDeviceHandle;
    use pci_resources::ResolvePciDeviceHandleParams;
    use pci_resources::ResolvedPciDevice;
    use vm_resource::ResolveResource;
    use vm_resource::declare_static_resolver;
    use vm_resource::kind::PciDeviceHandleKind;

    /// Resolver for the PCIe test endpoint.
    pub struct PcieTestDeviceResolver;

    declare_static_resolver!(
        PcieTestDeviceResolver,
        (PciDeviceHandleKind, PcieTestDeviceHandle)
    );

    impl ResolveResource<PciDeviceHandleKind, PcieTestDeviceHandle> for PcieTestDeviceResolver {
        type Output = ResolvedPciDevice;
        type Error = CreateError;

        fn resolve(
            &self,
            resource: PcieTestDeviceHandle,
            input: ResolvePciDeviceHandleParams<'_>,
        ) -> Result<Self::Output, Self::Error> {
            Ok(PcieTestDevice::new(
                input.register_mmio,
                input.shared_mem_mapper,
                input.dma_target.guest_memory().clone(),
                &resource,
            )?
            .into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chipset_device::mmio::ExternallyManagedMmioIntercepts;
    use test_with_tracing::test;

    const CONTROL: u64 = 0x1_0000_0000;
    const PAYLOAD: u64 = 0x2_0000_0000;
    const RAM_LEN: usize = 0x2000;

    fn new_device(
        payload_len: u64,
        backing: PayloadBacking,
    ) -> Result<PcieTestDevice, CreateError> {
        PcieTestDevice::new(
            &mut ExternallyManagedMmioIntercepts,
            None,
            GuestMemory::allocate(RAM_LEN),
            &PcieTestDeviceHandle {
                payload_len,
                backing,
            },
        )
    }

    /// Creates a device with an intercepted payload and places its BARs.
    fn placed_device() -> PcieTestDevice {
        let mut dev = new_device(0x4000, PayloadBacking::Intercepted).unwrap();
        for (offset, value) in [
            (0x10, CONTROL as u32),
            (0x14, (CONTROL >> 32) as u32),
            (0x18, PAYLOAD as u32),
            (0x1c, (PAYLOAD >> 32) as u32),
            // Memory space and bus master enable.
            (0x04, 6),
        ] {
            dev.pci_cfg_write(offset, ByteEnabledDwordWrite::with_all_bytes_enabled(value))
                .unwrap();
        }
        dev
    }

    fn read(dev: &mut PcieTestDevice, address: u64) -> u64 {
        let mut data = [0; 8];
        dev.mmio_read(address, &mut data).unwrap();
        u64::from_le_bytes(data)
    }

    fn write(dev: &mut PcieTestDevice, address: u64, value: u64) {
        dev.mmio_write(address, &value.to_le_bytes()).unwrap();
    }

    fn dma(dev: &mut PcieTestDevice, command: u64, address: u64) -> u64 {
        write(dev, CONTROL + regs::DMA_ADDRESS, address);
        write(dev, CONTROL + regs::DMA_COMMAND, command);
        read(dev, CONTROL + regs::DMA_STATUS)
    }

    #[test]
    fn counts_payload_accesses() {
        let mut dev = placed_device();
        assert_eq!(read(&mut dev, CONTROL + regs::MAGIC), regs::MAGIC_VALUE);
        assert_eq!(
            read(&mut dev, CONTROL + regs::BACKING),
            regs::BACKING_INTERCEPTED
        );

        write(&mut dev, PAYLOAD + 0x3ff8, 0x1234);
        assert_eq!(read(&mut dev, PAYLOAD + 0x3ff8), 0x1234);
        assert_eq!(read(&mut dev, PAYLOAD), 0);
        assert_eq!(read(&mut dev, CONTROL + regs::READS), 2);
        assert_eq!(read(&mut dev, CONTROL + regs::WRITES), 1);
        assert_eq!(read(&mut dev, CONTROL + regs::LAST_OFFSET), 0);

        write(&mut dev, CONTROL + regs::RESET_COUNTERS, 1);
        assert_eq!(read(&mut dev, CONTROL + regs::READS), 0);
        assert_eq!(read(&mut dev, CONTROL + regs::WRITES), 0);
        assert_eq!(read(&mut dev, PAYLOAD + 0x3ff8), 0x1234);
    }

    #[test]
    fn dma_reports_success_and_faults() {
        let mut dev = placed_device();
        assert_eq!(read(&mut dev, CONTROL + regs::DMA_STATUS), regs::DMA_IDLE);

        write(&mut dev, CONTROL + regs::DMA_DATA, 0x5a5a);
        assert_eq!(dma(&mut dev, regs::DMA_WRITE, 0x1000), regs::DMA_OK);
        assert_eq!(dev.guest_memory.read_plain::<u64>(0x1000).unwrap(), 0x5a5a);

        write(&mut dev, CONTROL + regs::DMA_DATA, 0);
        assert_eq!(dma(&mut dev, regs::DMA_READ, 0x1000), regs::DMA_OK);
        assert_eq!(read(&mut dev, CONTROL + regs::DMA_DATA), 0x5a5a);

        // A failed read leaves the data register alone.
        assert_eq!(
            dma(&mut dev, regs::DMA_READ, RAM_LEN as u64),
            regs::DMA_FAULT
        );
        assert_eq!(read(&mut dev, CONTROL + regs::DMA_DATA), 0x5a5a);
        assert_eq!(dma(&mut dev, regs::DMA_WRITE, u64::MAX), regs::DMA_FAULT);
    }

    #[test]
    fn control_registers_reject_unsupported_accesses() {
        let mut dev = placed_device();
        let mut half = [0; 4];
        dev.mmio_read(CONTROL + regs::MAGIC + 4, &mut half).unwrap();
        assert_eq!(half, *b"TEST");

        assert!(matches!(
            dev.mmio_read(CONTROL + 4, &mut [0; 8]),
            IoResult::Err(IoError::InvalidAccessSize)
        ));
        assert!(matches!(
            dev.mmio_write(CONTROL + regs::DMA_DATA, &[0; 4]),
            IoResult::Err(IoError::InvalidAccessSize)
        ));
        assert!(matches!(
            dev.mmio_write(CONTROL + regs::DMA_DATA + 4, &[0; 8]),
            IoResult::Err(IoError::UnalignedAccess)
        ));
    }

    #[test]
    fn rejects_invalid_configurations() {
        for len in [0, 0x800, 0x3000, MAX_PAYLOAD_LEN * 2] {
            assert!(matches!(
                new_device(len, PayloadBacking::Intercepted),
                Err(CreateError::InvalidPayloadLen(_))
            ));
        }
        assert!(matches!(
            new_device(0x1000, PayloadBacking::Mapped),
            Err(CreateError::NoMemoryMapper)
        ));
    }
}
