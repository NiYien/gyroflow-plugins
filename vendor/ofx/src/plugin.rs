#![feature(plugin)]

use action::*;
use enums::*;
use handle::*;
use instance;
use ofx_sys::*;
use property::*;
use result::*;
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fmt;
use std::fmt::Display;
use std::sync::{Arc, OnceLock};
use suites::*;
use types::*;

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod dispatch_tests;

pub struct ApiVersion(pub Int);
pub struct PluginVersion(pub UnsignedInt, pub UnsignedInt);

#[derive(Debug)]
struct EnumIndex<T>
where
	T: std::cmp::Eq + std::hash::Hash + Clone,
{
	map: HashMap<String, T>,
	inverse_map: HashMap<T, String>,
}

impl<T> EnumIndex<T>
where
	T: std::cmp::Eq + std::hash::Hash + Clone,
{
	pub fn new() -> EnumIndex<T> {
		EnumIndex {
			map: HashMap::new(),
			inverse_map: HashMap::new(),
		}
	}

	pub fn insert(&mut self, key_bytes: &[u8], value: T) {
		if let Ok(cstr) = CStr::from_bytes_with_nul(key_bytes) {
			if let Ok(key) = cstr.to_str() {
				self.map.insert(key.to_owned(), value.clone());
				self.inverse_map.insert(value, key.to_owned());
			}
		} else {
			error!("Was unable to add {:?} key, this is a bug", key_bytes)
		}
	}

	pub fn find(&self, c_key: &[u8]) -> Option<T> {
		let cstr = CString::new(c_key).ok()?;
		let key = cstr.into_string().ok()?;
		self.map.get(&key).cloned()
	}
}

#[derive(Debug)]
pub enum RawMessage {
	SetHost {
		host: OfxHost,
	},
	MainEntry {
		action: CharPtr,
		handle: VoidPtr,
		in_args: OfxPropertySetHandle,
		out_args: OfxPropertySetHandle,
	},
}

pub trait Dispatch {
	fn dispatch(&self, message: RawMessage) -> Result<Int> {
		OK
	}
}

pub trait Plugin: Dispatch + MapAction + Execute {
	fn suites(&self) -> &Suites;
}

fn action_trace_enabled() -> bool {
	static ENABLED: OnceLock<bool> = OnceLock::new();
	*ENABLED.get_or_init(|| {
		std::env::var("GYROFLOW_OFX_ACTION_TRACE")
			.ok()
			.map(|v| {
				let v = v.trim();
				v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on")
			})
			.unwrap_or(false)
	})
}

fn action_trace_elapsed_ms() -> u128 {
	static START: OnceLock<std::time::Instant> = OnceLock::new();
	START.get_or_init(std::time::Instant::now).elapsed().as_millis()
}

pub struct PluginDescriptor {
	plugin_id: CString,
	module_name: String,
	plugin_index: usize,
	host: OnceLock<OfxHost>,
	suites: OnceLock<Suites>,
	instance: Box<dyn Execute>,
	global_action_index: EnumIndex<GlobalAction>,
	image_effect_action_index: EnumIndex<ImageEffectAction>,
	ofx_plugin: OfxPlugin, // need an owned copy for the lifetime of the plugin
}

// Descriptor state is published once. Host handles and suite tables support OFX
// calls from main/render threads; the handler itself must implement Send + Sync.
unsafe impl Send for PluginDescriptor {}
unsafe impl Sync for PluginDescriptor {}

pub struct PluginContext {
	host: ImageEffectHost,
	suites: Suites,
}

pub trait Runnable: Sized + Send + Sync {
	fn run(&mut self, thread_index: UnsignedInt, thread_max: UnsignedInt);
	unsafe extern "C" fn run_myself(
		thread_index: UnsignedInt,
		thread_max: UnsignedInt,
		me: VoidPtrMut,
	) {
		(*(me as *mut Self)).run(thread_index, thread_max)
	}
}

impl PluginContext {
	pub fn get_host(&self) -> ImageEffectHost {
		self.host.clone()
	}

	pub fn num_threads(&self) -> Result<u32> {
		let mut c_num_threads: UnsignedInt = 0;
		to_result! { suite_call!(multiThreadNumCPUs in self.suites.multi_thread; &mut c_num_threads as *mut UnsignedInt)
		=> c_num_threads}
	}

	fn run_in_threads_internal(
		&self,
		function: ThreadFunction,
		n_threads: UnsignedInt,
		custom_arg: VoidPtrMut,
	) -> Result<()> {
		suite_fn!(multiThread in self.suites.multi_thread; function, n_threads, custom_arg)
	}

	pub fn run_in_threads<R>(&self, n_threads: UnsignedInt, runnable: &mut R) -> Result<()>
	where
		R: Runnable,
	{
		self.run_in_threads_internal(
			Some(R::run_myself),
			n_threads,
			(runnable as *mut R) as VoidPtrMut,
		)?;
		Ok(())
	}
}

impl Display for PluginDescriptor {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(
			f,
			"module:{} id:{:?} index:{}",
			self.module_name, self.plugin_id, self.plugin_index
		)
	}
}

impl MapAction for PluginDescriptor {
	fn map_action(
		&self,
		action: CharPtr,
		handle: VoidPtr,
		in_args: OfxPropertySetHandle,
		out_args: OfxPropertySetHandle,
	) -> Result<Action> {
		macro_rules! map_args {
			($action:ident()) => {
				Ok(Action::$action(self.new_image_effect_raw(handle)?))
			};
			($action:ident(in_args)) => {
				Ok(Action::$action(
					self.new_image_effect_raw(handle)?,
					self.typed_properties(build_typed::<paste::paste! { [<$action InArgs>] }>, in_args)?,
					))
			};
			($action:ident(out_args)) => {
				Ok(Action::$action(
					self.new_image_effect_raw(handle)?,
					self.typed_properties(
						build_typed::<paste::paste! { [<$action OutArgs>] }>,
						out_args,
					)?,
					))
			};
			($action:ident(in_args, out_args)) => {
				Ok(Action::$action(
					self.new_image_effect_raw(handle)?,
					self.typed_properties(build_typed::<paste::paste! { [<$action InArgs>] }>, in_args)?,
					self.typed_properties(
						build_typed::<paste::paste! { [<$action OutArgs>] }>,
						out_args,
					)?,
					))
			};
		};
		let name = unsafe { CStr::from_ptr(action) }.to_bytes();
		if let Some(action) = self.image_effect_action_index.find(name) {
			use ImageEffectAction::*;
			match action {
				DescribeInContext => map_args! { DescribeInContext(in_args) },
				GetRegionOfDefinition => map_args! { GetRegionOfDefinition(in_args, out_args) },
				GetRegionsOfInterest => map_args! { GetRegionsOfInterest(in_args, out_args) },
				IsIdentity => map_args! { IsIdentity(in_args, out_args) },
				GetClipPreferences => map_args! { GetClipPreferences(out_args) },
				GetTimeDomain => map_args!(GetTimeDomain(out_args)),
				BeginSequenceRender => map_args! { BeginSequenceRender(in_args) },
				Render => map_args! { Render(in_args) },
				EndSequenceRender => map_args!(EndSequenceRender(in_args)),
				GetFramesNeeded => map_args!(GetFramesNeeded()),
				_ => Ok(Action::Unhandled),
			}
		} else if let Some(action) = self.global_action_index.find(name) {
			use GlobalAction::*;
			match action {
				Load => Ok(Action::Load),     // handled by the library
				Unload => Ok(Action::Unload), // handled by the library
				Describe => map_args!(Describe()),
				SyncPrivateData => map_args! { SyncPrivateData() },
				PurgeCaches => map_args! { PurgeCaches() },
				CreateInstance => map_args!(CreateInstance()),
				BeginInstanceEdit => map_args!(BeginInstanceEdit()),
				EndInstanceEdit => map_args!(EndInstanceEdit()),
				OpenGLContextAttached => map_args!(OpenGLContextAttached()),
				OpenGLContextDetached => map_args!(OpenGLContextDetached()),
				BeginInstanceChanged => map_args!(BeginInstanceChanged(in_args)),
				InstanceChanged => map_args!(InstanceChanged(in_args)),
				EndInstanceChanged => map_args!(EndInstanceChanged(in_args)),
				DestroyInstance => map_args!(DestroyInstance()), // handled by the library
				_ => Ok(Action::Unhandled),
			}
		} else {
			debug!("map_action: Unhandled action {:?}", unsafe {
				CStr::from_ptr(action)
			});
			Ok(Action::Unhandled)
		}
	}
}

impl Filter for PluginDescriptor {
	fn before_execute(&self, action: &Action) -> Result<Int> {
		match action {
			Action::Load => self.load(),
			Action::Unload => self.unload(),
			_ => OK,
		}?;

		OK
	}

	fn after_execute(
		&self,
		context: &PluginContext,
		action: &mut Action,
		_status: Result<Int>,
	) -> Result<Int> {
		match action {
			Action::DestroyInstance(ref mut effect) => effect.drop_instance_data(),
			_ => Ok(()),
		}?;

		OK
	}
}

impl Dispatch for PluginDescriptor {
	fn dispatch(&self, message: RawMessage) -> Result<Int> {
		match message {
			RawMessage::SetHost { host } => {
				let _ = self.host.set(host);
				OK
			}
			RawMessage::MainEntry {
				action,
				handle,
				in_args,
				out_args,
			} => {
				let action_label = action_trace_enabled().then(|| {
					unsafe { CStr::from_ptr(action) }.to_string_lossy().into_owned()
				});
				let mut mapped_action = self.map_action(action, handle, in_args, out_args)?;
				if instance::is_borrowed(handle as usize) {
					// These notifications acknowledge our own host writes while the
					// outer callback already owns the private state. Do not borrow it twice.
					let status = match mapped_action {
						Action::InstanceChanged(_, ref args) if args.get_change_reason()? == Change::PluginEdited => OK,
						Action::BeginInstanceChanged(..) | Action::EndInstanceChanged(..)
						| Action::BeginInstanceEdit(..) | Action::EndInstanceEdit(..)
						| Action::GetFramesNeeded(..) | Action::Unhandled
						| Action::GetClipPreferences(..) | Action::GetRegionOfDefinition(..)
						| Action::GetRegionsOfInterest(..) | Action::SyncPrivateData(..) => REPLY_DEFAULT,
						_ => Err(Error::InvalidAction),
					};
					if let Some(ref name) = action_label {
						info!(
							target: "ofx_trace",
							"phase=reentrant t_ms={} tid={:?} handle={:p} action={} status={:?}",
							action_trace_elapsed_ms(),
							std::thread::current().id(),
							handle,
							name,
							status
						);
					}
					return status;
				}

				self.before_execute(&mapped_action)?;

				if let Some(ref name) = action_label {
					info!(
						target: "ofx_trace",
						"phase=enter t_ms={} tid={:?} handle={:p} action={}",
						action_trace_elapsed_ms(),
						std::thread::current().id(),
						handle,
						name
					);
				}

				let status = if let (Some(host), Some(suites)) = (self.host.get(), self.suites.get().cloned()) {
					let plugin_context = PluginContext {
						host: ImageEffectHost::new(host.host, suites.property()),
						suites,
					};
					let status = self.execute(&plugin_context, &mut mapped_action);
					self.after_execute(&plugin_context, &mut mapped_action, status)?;
					status
				} else {
					OK
				};
				if let Some(ref name) = action_label {
					info!(
						target: "ofx_trace",
						"phase=leave t_ms={} tid={:?} handle={:p} action={} status={:?}",
						action_trace_elapsed_ms(),
						std::thread::current().id(),
						handle,
						name,
						status
					);
				}
				status
			}
		}
	}
}

impl Execute for PluginDescriptor {
	fn execute(&self, context: &PluginContext, action: &mut Action) -> Result<Int> {
		self.instance.execute(context, action)
	}
}

impl PluginDescriptor {
	pub(crate) fn new(
		plugin_index: usize,
		module_name: &'static str,
		name: &'static str,
		api_version: ApiVersion,
		plugin_version: PluginVersion,
		instance: Box<dyn Execute>,
		set_host: SetHost,
		main_entry: MainEntry,
	) -> PluginDescriptor {
		let plugin_id = CString::new(name).unwrap();

		let ofx_plugin = OfxPlugin {
			pluginApi: static_str!(kOfxImageEffectPluginApi),
			apiVersion: api_version.0,
			pluginVersionMajor: plugin_version.0,
			pluginVersionMinor: plugin_version.1,
			pluginIdentifier: plugin_id.as_ptr(),
			setHost: Some(set_host),
			mainEntry: Some(main_entry),
		};

		let mut global_action_index = EnumIndex::new();
		let mut image_effect_action_index = EnumIndex::new();
		use ofx_sys::*;
		macro_rules! global_add {
			($id:ident) => {
				debug!(
					"kOfxAction{} GlobalAction::{}",
					stringify!($id),
					stringify!($id)
					);
				global_action_index.insert(paste::paste! { [<kOfxAction $id>] }, GlobalAction::$id)
			};
		}
		macro_rules! image_effect_add {
			($id:ident) => {
				debug!(
					"kOfxImageEffectAction{} ImageEffectAction::{}",
					stringify!($id),
					stringify!($id)
					);
				image_effect_action_index.insert(
					paste::paste! { [<kOfxImageEffectAction $id>] },
					ImageEffectAction::$id,
					)
			};
		}

		global_add!(Load);
		global_add!(Describe);
		global_add!(Unload);
		global_add!(PurgeCaches);
		global_add!(SyncPrivateData);
		global_add!(CreateInstance);
		global_add!(DestroyInstance);
		global_add!(BeginInstanceChanged);
		global_add!(InstanceChanged);
		global_add!(EndInstanceChanged);
		global_add!(BeginInstanceEdit);
		global_add!(EndInstanceEdit);
		global_add!(OpenGLContextAttached);
		global_add!(OpenGLContextDetached);
		global_add!(Dialog);

		image_effect_add!(GetRegionOfDefinition);
		image_effect_add!(GetRegionsOfInterest);
		image_effect_add!(GetTimeDomain);
		image_effect_add!(GetFramesNeeded);
		image_effect_add!(GetClipPreferences);
		image_effect_add!(IsIdentity);
		image_effect_add!(BeginSequenceRender);
		image_effect_add!(Render);
		image_effect_add!(EndSequenceRender);
		image_effect_add!(DescribeInContext);
		image_effect_add!(GetInverseDistortion);
		image_effect_add!(InvokeHelp);
		image_effect_add!(InvokeAbout);
		image_effect_add!(VegasKeyframeUplift);

		PluginDescriptor {
			plugin_index,
			module_name: module_name.to_owned(),
			plugin_id,
			instance,
				host: OnceLock::new(),
				suites: OnceLock::new(),
			global_action_index,
			image_effect_action_index,
			ofx_plugin,
		}
	}

	fn suites(&self) -> Result<&Suites> {
		self.suites.get().ok_or(Error::SuiteNotInitialized)
	}

	fn new_image_effect_raw(&self, ptr: VoidPtr) -> Result<ImageEffectHandle> {
		self.new_image_effect(unsafe { ptr as OfxImageEffectHandle })
	}

	fn new_image_effect(&self, handle: OfxImageEffectHandle) -> Result<ImageEffectHandle> {
		let suites = self.suites()?;
		let property_suite = suites.property();
		let image_effect_suite = suites.image_effect();
		let image_effect_opengl_render = suites.image_effect_opengl_render();
		let parameter_suite = suites.parameter();
		Ok(ImageEffectHandle::new(
			handle,
			property_suite,
			image_effect_suite,
			image_effect_opengl_render,
			parameter_suite,
		))
	}

	fn typed_properties<T, F>(&self, constructor: F, handle: OfxPropertySetHandle) -> Result<T>
	where
		F: Fn(OfxPropertySetHandle, Arc<OfxPropertySuiteV1>) -> T,
	{
		let property_suite = self.suites()?.property();
		Ok(constructor(handle, property_suite))
	}

	fn load(&self) -> Result<Int> {
		let host = self.host.get().ok_or(Error::HostNotReady)?;
		let fetch_suite = host.fetchSuite.ok_or(Error::HostNotReady)?;

		const V1: Int = 1;
		const V2: Int = 2;

		debug!("Fetching suites");
		macro_rules! fetch_suite {
			($suite_name:ident, $suite_version:ident) => {
				unsafe {
					let suiteptr = fetch_suite(
						host.host as OfxPropertySetHandle,
						CStr::from_bytes_with_nul_unchecked(paste::paste! { [<kOfx $suite_name Suite>] }).as_ptr(),
						$suite_version,
						);
					if suiteptr.is_null() {
						error!("Failed to load {}", stringify!($suite_name));
						None
					} else {
						debug!(
							"Found suite '{}' at {:?}",
							stringify!($suite_name),
							suiteptr
						);
						unsafe {
							Some(*unsafe {
								suiteptr
									as *const paste::paste! { [<Ofx $suite_name Suite $suite_version >] }
							})
							}
						}
					}
			};
		};

		let _ = self.suites.set(Suites::new(
			fetch_suite!(ImageEffect, V1).ok_or(Error::InvalidSuite)?,
			fetch_suite!(Property, V1).ok_or(Error::InvalidSuite)?,
			fetch_suite!(Parameter, V1).ok_or(Error::InvalidSuite)?,
			fetch_suite!(Memory, V1).ok_or(Error::InvalidSuite)?,
			fetch_suite!(MultiThread, V1).ok_or(Error::InvalidSuite)?,
			fetch_suite!(Message, V1).ok_or(Error::InvalidSuite)?,
			fetch_suite!(Message, V2),
			fetch_suite!(Progress, V1).ok_or(Error::InvalidSuite)?,
			fetch_suite!(Progress, V2),
			fetch_suite!(TimeLine, V1).ok_or(Error::InvalidSuite)?,
			fetch_suite!(ParametricParameter, V1),
			fetch_suite!(ImageEffectOpenGLRender, V1),
		));
		info!("Loaded plugin");
		OK
	}

	fn unload(&self) -> Result<Int> {
		OK
	}

	pub fn ofx_plugin(&self) -> &OfxPlugin {
		&self.ofx_plugin
	}
}

impl Plugin for PluginDescriptor {
	fn suites(&self) -> &Suites {
		self.suites.get().unwrap()
	}
}
