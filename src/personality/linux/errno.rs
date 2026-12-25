// ============================================================
// personality/linux/errno.rs
// The core's errors by the names and numbers Linux has for them. A call
// that fails gives its program the number, negated, which is what `-` does
// to an error here: `return -EINVAL`.
// ============================================================

use crate::error::Error;

macro_rules! errnos {
    ($($name:ident = $number:literal, $error:ident;)*) => {
        $(pub use Error::$error as $name;)*

        impl Error {
            /// Linux's number for it.
            pub const fn errno(self) -> i64 {
                match self {
                    $(Error::$error => $number,)*
                    Error::MustWait => Error::WouldWait.errno(),
                }
            }
        }
    };
}

// ERESTARTSYS isn't one a program ever sees. A call that's to start over
// after a signal returns it, and on the way out it becomes EINTR, or the
// call starts over (`process::deliver_signals`). It's Linux's own internal
// number.
errnos! {
    EPERM = 1, NotPermitted;
    ENOENT = 2, NotFound;
    ESRCH = 3, NoSuchProcess;
    EINTR = 4, Interrupted;
    EIO = 5, DeviceFailed;
    ENXIO = 6, NothingThere;
    E2BIG = 7, TooManyArguments;
    ENOEXEC = 8, NotAProgram;
    EBADF = 9, NotOpen;
    ECHILD = 10, NoChildren;
    EAGAIN = 11, WouldWait;
    ENOMEM = 12, OutOfMemory;
    EACCES = 13, AccessDenied;
    EFAULT = 14, BadAddress;
    EBUSY = 16, Busy;
    ETXTBSY = 26, Running;
    EEXIST = 17, AlreadyExists;
    EXDEV = 18, OtherFilesystem;
    ENODEV = 19, NoSuchDevice;
    ENOTDIR = 20, NotADirectory;
    EISDIR = 21, IsADirectory;
    EINVAL = 22, InvalidArgument;
    EMFILE = 24, TooManyOpen;
    ENOTTY = 25, NotForThisFile;
    EFBIG = 27, FileTooLarge;
    ENOSPC = 28, DiskFull;
    EROFS = 30, ReadOnly;
    ESPIPE = 29, NoPosition;
    EMLINK = 31, TooManyLinks;
    EPIPE = 32, NoReader;
    EDOM = 33, OutOfDomain;
    ERANGE = 34, TooSmall;
    EDEADLK = 35, Deadlock;
    ENAMETOOLONG = 36, NameTooLong;
    ENOSYS = 38, NoSuchCall;
    ENOTEMPTY = 39, NotEmpty;
    ELOOP = 40, TooManyLinksFollowed;
    ENODATA = 61, NoData;
    ENONET = 64, NotOnNetwork;
    EPROTO = 71, ProtocolError;
    EOVERFLOW = 75, TooLargeToTell;
    ENOTSOCK = 88, NotASocket;
    EDESTADDRREQ = 89, NoDestination;
    EMSGSIZE = 90, MessageTooLong;
    EPROTOTYPE = 91, WrongSocketType;
    ENOPROTOOPT = 92, NoSuchOption;
    EPROTONOSUPPORT = 93, NoSuchProtocol;
    ESOCKTNOSUPPORT = 94, NoSuchSocketType;
    EOPNOTSUPP = 95, NotSupported;
    EAFNOSUPPORT = 97, NoSuchAddressFamily;
    EADDRINUSE = 98, AddressInUse;
    EADDRNOTAVAIL = 99, AddressNotOurs;
    ENETDOWN = 100, NetworkDown;
    ENETUNREACH = 101, NetworkUnreachable;
    ECONNABORTED = 103, ConnectionAborted;
    ECONNRESET = 104, ConnectionReset;
    ENOBUFS = 105, NoBuffers;
    EISCONN = 106, AlreadyConnected;
    ENOTCONN = 107, NotConnected;
    ETIMEDOUT = 110, TimedOut;
    ECONNREFUSED = 111, ConnectionRefused;
    EHOSTDOWN = 112, HostDown;
    EHOSTUNREACH = 113, HostUnreachable;
    EALREADY = 114, AlreadyUnderWay;
    EINPROGRESS = 115, UnderWay;
    ERESTARTSYS = 512, InterruptedEarly;
}

impl core::ops::Neg for Error {
    type Output = i64;

    fn neg(self) -> i64 {
        -self.errno()
    }
}
