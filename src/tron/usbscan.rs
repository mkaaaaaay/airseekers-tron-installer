//! The Tron on Windows through usbscan.sys, a driver every Windows brings along: a program sends control and bulk
//! transfers through it. WinUSB does not do: its start asks the device for GET_STATUS, and the boot ROM of the RK3588
//! hangs on that and takes no loader any more.

use std::io::{self, Read};

/// The name of the driver service.
#[cfg(windows)]
pub const DRIVER: &str = "usbscan";

/// Largest bulk packet of the Tron; a shorter one ends a transfer.
const PACKET: usize = 512;

/// Reads one transfer of up to `len` bytes; the driver may hand it over in pieces.
fn read_transfer(from: &mut impl Read, len: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0; len];
    let mut got = 0;
    while got < len {
        let n = from.read(&mut buf[got..])?;
        got += n;
        if n == 0 || n % PACKET != 0 {
            break;
        }
    }
    buf.truncate(got);
    Ok(buf)
}

#[cfg(windows)]
pub use scan::{Device, open};

#[cfg(windows)]
mod scan {
    use super::read_transfer;
    use anyhow::{Context, Result};
    use rockusb::device::{DeviceAsync, DeviceResultAsync, Error, TransportAsync};
    use rockusb::operation::{OperationSteps, UsbStep};
    use std::fs::File;
    use std::io::{self, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::sync::Arc;
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_Get_Device_Interface_List_SizeW,
        CM_Get_Device_Interface_ListW, CR_SUCCESS,
    };
    use windows_sys::Win32::Devices::Usb::{
        IO_BLOCK_EX, IOCTL_SEND_USB_REQUEST, IOCTL_SET_TIMEOUT, USBSCAN_TIMEOUT,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, DeviceIoControl};
    use windows_sys::core::GUID;

    /// GUID_DEVINTERFACE_IMAGE, the interface usbscan opens its devices through.
    const INTERFACE: GUID = GUID::from_u128(0x6bdd1fc6_810f_11d0_bec7_08002be2092f);
    /// Seconds until the driver gives a transfer up, below the limit of the caller.
    const TIMEOUT: u32 = 9;

    pub type Device = DeviceAsync<Scan>;

    pub struct Scan(Arc<File>);

    /// Opens the device; sends nothing to it.
    pub fn open(info: &nusb::DeviceInfo) -> Result<Device> {
        let path = path(info.instance_id()).context("usbscan does not run the device")?;
        let file = File::options().read(true).write(true).open(path)?;
        let limit = USBSCAN_TIMEOUT {
            TimeoutRead: TIMEOUT,
            TimeoutWrite: TIMEOUT,
            TimeoutEvent: TIMEOUT,
        };
        ioctl(&file, IOCTL_SET_TIMEOUT, &limit, &[]).context("set the time limit")?;
        Ok(Device::new(Scan(Arc::new(file))))
    }

    /// The path of the usbscan interface of a device instance.
    fn path(instance: &std::ffi::OsStr) -> Option<String> {
        let id: Vec<u16> = instance.encode_wide().chain(Some(0)).collect();
        let flags = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
        let mut len = 0u32;
        // SAFETY: id ends with NUL, the pointers outlive the call.
        if unsafe { CM_Get_Device_Interface_List_SizeW(&mut len, &INTERFACE, id.as_ptr(), flags) }
            != CR_SUCCESS
        {
            return None;
        }
        let mut list = vec![0u16; len as usize];
        // SAFETY: as above, list holds the len characters the call may write.
        if unsafe {
            CM_Get_Device_Interface_ListW(&INTERFACE, id.as_ptr(), list.as_mut_ptr(), len, flags)
        } != CR_SUCCESS
        {
            return None;
        }
        crate::tron::usb_driver::strings(&list).into_iter().next()
    }

    /// One request to the driver with the struct it takes and the data it reads.
    fn ioctl<T>(file: &File, code: u32, input: &T, data: &[u8]) -> io::Result<()> {
        let mut returned = 0u32;
        // SAFETY: input and data outlive the call, which waits for its end; the driver only reads data here.
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                code,
                std::ptr::from_ref(input).cast(),
                size_of::<T>() as u32,
                data.as_ptr().cast_mut().cast(),
                data.len() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Ends a transfer nobody waits for any more; its thread would hold the device and the end of the program.
    struct CancelOnDrop<'a>(&'a File);

    impl Drop for CancelOnDrop<'_> {
        fn drop(&mut self) {
            // SAFETY: the handle is open; without a transfer the call does nothing.
            unsafe { CancelIoEx(self.0.as_raw_handle(), std::ptr::null()) };
        }
    }

    impl Scan {
        /// Runs one blocking transfer beside the page of the installer.
        async fn run<T: Send + 'static>(
            &self,
            transfer: impl FnOnce(&File) -> io::Result<T> + Send + 'static,
        ) -> std::result::Result<T, Error<io::Error>> {
            let file = self.0.clone();
            let _cancel = CancelOnDrop(&self.0);
            tokio::task::spawn_blocking(move || transfer(&file))
                .await
                .unwrap_or_else(|e| Err(io::Error::other(e)))
                .map_err(Error::UsbError)
        }
    }

    impl TransportAsync for Scan {
        type TransportError = io::Error;

        async fn handle_operation<O, T>(&mut self, mut operation: O) -> DeviceResultAsync<T, Self>
        where
            O: OperationSteps<T> + Send,
            T: Send,
        {
            loop {
                match operation.step() {
                    UsbStep::WriteBulk { data } => {
                        let data = data.to_vec();
                        self.run(move |mut file| file.write_all(&data)).await?;
                    }
                    UsbStep::ReadBulk { data } => {
                        let len = data.len();
                        let got = self
                            .run(move |mut file| read_transfer(&mut file, len))
                            .await?;
                        data[..got.len()].copy_from_slice(&got);
                    }
                    UsbStep::WriteControl {
                        request_type,
                        request,
                        value,
                        index,
                        data,
                    } => {
                        let data = data.to_vec();
                        self.run(move |file| {
                            let block = IO_BLOCK_EX {
                                uOffset: value.into(),
                                uLength: data.len() as u32,
                                pbyData: data.as_ptr().cast_mut(),
                                uIndex: index.into(),
                                bRequest: request,
                                bmRequestType: request_type,
                                fTransferDirectionIn: 0,
                            };
                            ioctl(file, IOCTL_SEND_USB_REQUEST, &block, &data)
                        })
                        .await?;
                    }
                    UsbStep::Finished(result) => break result.map_err(Into::into),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hands out the given pieces, one per read.
    struct Pieces(Vec<usize>);

    impl Read for Pieces {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            assert!(!self.0.is_empty(), "read past the end of the transfer");
            let n = self.0.remove(0).min(buf.len());
            buf[..n].fill(7);
            Ok(n)
        }
    }

    #[test]
    fn a_transfer_ends_when_full_or_at_a_short_packet() {
        let len = |pieces: &[usize], len| {
            let mut from = Pieces(pieces.to_vec());
            let got = read_transfer(&mut from, len).unwrap().len();
            assert!(from.0.is_empty(), "{:?} left", from.0);
            got
        };
        assert_eq!(len(&[65536, 65536], 131072), 131072);
        assert_eq!(len(&[13], 13), 13);
        // The status instead of the data: the command failed.
        assert_eq!(len(&[13], 4096), 13);
        assert_eq!(len(&[512, 0], 4096), 512);
    }
}
