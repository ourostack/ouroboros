# Runs the census child on Windows in a job object that ends every process in it when this one ends, however it ends:
# Windows has no process groups to kill. processes.mts starts it, with the program and its arguments in the environment.
# It calls .NET alone: a cmdlet makes PowerShell search its modules, and Add-Type runs a compiler, which take seconds.
$ErrorActionPreference = "Stop"
$assembly = [AppDomain]::CurrentDomain.DefineDynamicAssembly([Reflection.AssemblyName]::new("OuroCensus"), [Reflection.Emit.AssemblyBuilderAccess]::Run)
$builder = $assembly.DefineDynamicModule("OuroCensus").DefineType("OuroCensusJob", [Reflection.TypeAttributes]"Public, Class")
foreach ($call in @(
    @("CreateJobObjectW", [IntPtr], [Type[]]@([IntPtr], [IntPtr])),
    @("SetInformationJobObject", [bool], [Type[]]@([IntPtr], [int], [IntPtr], [int])),
    @("AssignProcessToJobObject", [bool], [Type[]]@([IntPtr], [IntPtr])),
    @("GetCurrentProcess", [IntPtr], [Type[]]@()))) {
  $method = $builder.DefinePInvokeMethod($call[0], "kernel32.dll", [Reflection.MethodAttributes]"Public, Static, PinvokeImpl", [Reflection.CallingConventions]::Standard, $call[1], $call[2], [Runtime.InteropServices.CallingConvention]::Winapi, [Runtime.InteropServices.CharSet]::Unicode)
  $method.SetImplementationFlags([Reflection.MethodImplAttributes]::PreserveSig)
}
$kernel = $builder.CreateType()
# A JOBOBJECT_EXTENDED_LIMIT_INFORMATION, all zero but its LimitFlags at byte 16: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
$size = if ([IntPtr]::Size -eq 8) { 144 } else { 112 }
$limits = [Runtime.InteropServices.Marshal]::AllocHGlobal($size)
[Runtime.InteropServices.Marshal]::Copy([byte[]]::new($size), 0, $limits, $size)
[Runtime.InteropServices.Marshal]::WriteInt32($limits, 16, 0x2000)
# The handle stays open until this process ends, which is what closes the job.
$job = $kernel::CreateJobObjectW([IntPtr]::Zero, [IntPtr]::Zero)
if ($job -eq [IntPtr]::Zero) { throw "can't create a job object" }
if (-not $kernel::SetInformationJobObject($job, 9, $limits, $size)) { throw "can't set the job object's limits" }
if (-not $kernel::AssignProcessToJobObject($job, $kernel::GetCurrentProcess())) { throw "can't enter the job object" }
$start = [Diagnostics.ProcessStartInfo]::new()
$start.FileName = $env:OURO_CENSUS_NODE
$start.Arguments = $env:OURO_CENSUS_ARGS
$start.UseShellExecute = $false
# What the child needs no more, and what PowerShell added.
foreach ($name in "OURO_CENSUS_JOB", "OURO_CENSUS_NODE", "OURO_CENSUS_ARGS", "PSModulePath", "PSExecutionPolicyPreference", "PATHEXT") { $start.EnvironmentVariables.Remove($name) }
[Console]::Error.Write("ax-census: starting the walkers`n")
$walkers = [Diagnostics.Process]::Start($start)
$walkers.WaitForExit()
exit $walkers.ExitCode
